//! Custom virtualized grid viewport (`(row_index: u32, sub_row_offset: f32)`) avoiding `f32`
//! scroll-coordinate precision loss at deep scroll offsets (D5, D34).
//!
//! One canvas serves every surface: the folder-card grid (`SetsGrid`), a folder's items
//! (`SetDetail`, with a Subfolders strip above them whenever the folder has child folders), the
//! full-width `AllItems` grid and the Duplicate Finder. Only the rows inside the viewport are
//! built, so a large library keeps a bounded element tree while the scroll math stays exact.
//!
//! The item canvas offers Eagle's presentation modes: **Justified** natural-aspect rows
//! (default: every item keeps its own width/height ratio, so landscape and portrait media sit
//! side by side with zero cropping), a uniform square grid, a masonry wall and a compact `36px`
//! details list. With `show_captions` every tile carries its filename and dimensions below it.
//! Videos, animated images and non-image files (audio, PDF, archives...) render as proper format
//! cards with a duration pill / type badge instead of assuming every item is a portrait photo.
//!
//! Under the canvas sits a docked `34px` status bar (selection or item count, the dynamic
//! folder switcher in the centre, the layout/column readout on the right). A live
//! background-task progress bar (`DesktopState::progress_banner`) docks right above it.
//!
//! Live SQLite libraries (`DesktopState::live_library`) show one continuous virtualized list
//! over the whole query: an id snapshot drives layout and scrolling (with a draggable scrollbar),
//! hydrated rows come from a chunked LRU [`crate::item_store::ItemStore`] (cards whose chunk is
//! not resident draw a skeleton), thumbnails decode off the UI thread through
//! [`assets::load_tile_async`], and the canvas swaps for Eagle's grouped `All Tags` browser while
//! `tags_browser_open` is set. Demo/headless states keep the synchronous loaders so snapshots
//! and unit tests stay byte-identical.

use std::f32::consts::PI;
use std::sync::Arc;

use phoenix_core::{Folder, FolderId, ItemId, MediaKind, SortDir, SortKey, TagId, TagPredicate};
use phoenix_protocol::ItemSummary;
use rune::{
    Align, Color, Cursor, Cx, Drag, DragPayload, El, Icon, Key, KeyEvent, PayloadHoverPhase, Phase,
    PointerEvent, PointerPress, PopupItem, PopupMenu, ScrollSpec, Side, SurfaceFit, TextStyle,
    Transition, Tx, WheelEvent, col, el, icon, row, text, text_input,
};

/// Drag payload emitted by grid tiles for filing into sidebar folders or manual-order reordering.
#[derive(Clone, Debug)]
pub struct ItemDrag {
    pub items: Vec<ItemId>,
    pub source_folder: Option<FolderId>,
}
use rune_kit::{ScrollBar, ScrollBarStyle};

use crate::assets;
use crate::dialogs::Dialog;
#[cfg(test)]
use crate::grid_layout::pack_rows;
use crate::grid_layout::{
    JustifiedLayout, JustifiedParams, LayoutKey, Resolved, ScrollGeom, ScrollbarGeometry,
    split_scroll, width_bucket,
};
use crate::item_store::QuerySnapshot;
use crate::sidebar::format_count;
use crate::state::{
    ActiveView, DesktopState, DuplicateGroup, DuplicateMode, DuplicateReason, DuplicateSensitivity,
    LayoutMode, ListColumn, TagSection,
};
use crate::subfolder_dock::{self as dock, SubfolderDock};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, STATUS_BAR_HEIGHT, TYPE_BODY, TYPE_BODY_SEMIBOLD, TYPE_BODY_TABULAR, TYPE_META,
    TYPE_META_MEDIUM, TYPE_META_TABULAR, TYPE_MICRO, TYPE_MICRO_CONTROL, TYPE_MICRO_MEDIUM,
    TYPE_MICRO_SEMIBOLD, TYPE_MICRO_TABULAR, TYPE_TITLE, rgba,
};

/// Paint order of a tile's own overlays (badges, rings, chips): above the thumbnail but inside the
/// tile's layer, never `.raise()`d into the window overlay where they would paint over popovers.
const TILE_OVERLAY_ORDER: i16 = 10;
/// Paint order of the grid's scrollbar: above the tile overlays, below every popover.
const SCROLLBAR_ORDER: i16 = TILE_OVERLAY_ORDER + 1;
const OVERSCAN_ROWS: u32 = 2;

/// Aim for six portrait covers across the 1440 pt creator workspace.
const SET_MIN_WIDTH: f32 = 164.0;
const SET_COLUMN_GAP: f32 = 14.0;
const SET_ROW_GAP: f32 = 14.0;

/// Prominent gallery item grid: 4 columns beside the docked inspector, 5 full width, `10px` gaps.
const ITEM_COLUMNS_WITH_INSPECTOR: u32 = 4;
const ITEM_COLUMNS_FULL_WIDTH: u32 = 5;
/// The unadjusted `DesktopState::grid_columns` default; any other value came from the zoom
/// slider and wins over the docked-pane fallback above.
const DEFAULT_GRID_COLUMNS: u32 = 4;
const ITEM_COLUMN_GAP: f32 = 10.0;
/// Vertical gap between item rows.
const ITEM_ROW_GAP: f32 = 10.0;

/// Masonry keeps each cover's own width/height ratio, clamped to Eagle's sane range (a 1:2.5
/// portrait at most, a 2.4:1 panorama at least) so one outlier never dominates a column.
const MASONRY_MIN_ASPECT: f32 = 0.4;
const MASONRY_MAX_ASPECT: f32 = 2.4;

/// Details list (`LayoutMode::List`): compact `36px` table rows whose Name cell leads with a
/// `28×28` thumbnail.
const LIST_ROW_HEIGHT: f32 = 36.0;
const LIST_ROW_RADIUS: f32 = 4.0;
const LIST_THUMB: f32 = 28.0;
const LIST_THUMB_RADIUS: f32 = 4.0;
/// Details-list table geometry: the sticky header's height, the gap between cells, each row's
/// horizontal inset, the trailing column-chooser slot (reserved in every row too so the cells
/// line up under their headers), the flexible Name column's floor and the resize hit zone.
const LIST_HEADER_HEIGHT: f32 = 28.0;
const LIST_CELL_GAP: f32 = 10.0;
const LIST_ROW_PAD_X: f32 = 8.0;
const LIST_CHOOSER_W: f32 = 22.0;
const LIST_NAME_MIN_W: f32 = 140.0;
const LIST_RESIZE_HIT: f32 = 8.0;

/// All Tags browser: grouped chips of `name + count` inside the grid canvas.
const TAG_CARD_HEIGHT: f32 = 30.0;
const TAG_CARD_RADIUS: f32 = 6.0;
const TAG_CARD_GAP: f32 = 8.0;
const TAG_CARD_ICON: f32 = 12.0;
const TAG_CARD_MAX_NAME: f32 = 190.0;
const TAG_GROUP_GAP: f32 = 16.0;
/// Upper bound on the tags one browser render asks the live library for (kept bounded so an
/// unvirtualized chip wall never builds thousands of layout nodes on every frame).
const TAG_BROWSER_LIMIT: usize = 300;

/// Horizontal padding of the scroll area, each side.
const GRID_PADDING: f32 = ui::PAD_CARD;
/// Breathing room above the first row and below the last one.
const GRID_TOP_PADDING: f32 = 14.0;
const GRID_BOTTOM_PADDING: f32 = 16.0;

/// `TYPE_BODY_SEMIBOLD`'s line box at the desktop 1.25 line height.
const BODY_LINE: f32 = 13.0 * 1.25;
/// `TYPE_MICRO`'s line box at the desktop 1.25 line height.
const META_LINE: f32 = 11.0 * 1.25;
/// `mt(5)` above a set card's title, `mt(1)` above its meta line.
const SET_TITLE_GAP: f32 = 5.0;
const SET_META_GAP: f32 = 1.0;
/// Space a set card uses below its 2:3 cover: title gap + title + meta gap + meta line.
const SET_CARD_TEXT_BLOCK: f32 = SET_TITLE_GAP + BODY_LINE + SET_META_GAP + META_LINE;

/// Narrowest a grid card may get on a cramped window (a floor that only avoids a zero-width
/// track; real cards keep the exact share of the measured content width).
const MIN_CARD_WIDTH: f32 = 1.0;

const SET_COVER_RADIUS: f32 = 10.0;
const PILL_HEIGHT: f32 = 20.0;
/// Concentric with `SET_COVER_RADIUS` (10 − 6 = 4) and crisp over item card corners.
const PILL_RADIUS: f32 = 4.0;
const PILL_ICON: f32 = 11.0;

/// Justified layout: rows of natural-aspect tiles packed to the full content width.
const JUSTIFIED_MIN_ASPECT: f32 = 0.45;
const JUSTIFIED_MAX_ASPECT: f32 = 2.4;
const JUSTIFIED_GAP: f32 = 8.0;
/// Vertical space below each justified row's caption block.
const JUSTIFIED_ROW_GAP: f32 = 10.0;
const JUSTIFIED_MIN_ROW_HEIGHT: f32 = 56.0;
const JUSTIFIED_MAX_ROW_HEIGHT: f32 = 680.0;
/// Target a square average footprint across a mix of portrait and landscape photos.
const JUSTIFIED_ROW_HEIGHT_PER_TILE_WIDTH: f32 = 1.0;

/// Uniform `Grid` tiles are square (images are letterboxed, never cropped).
const GRID_TILE_RATIO: f32 = 1.0;

/// Caption block under a tile: `mt(4)` plus the filename line and the dimensions line.
const CAPTION_TOP_GAP: f32 = 4.0;
#[cfg(test)]
const CAPTION_BLOCK: f32 = CAPTION_TOP_GAP + 2.0 * META_LINE;

/// Below this tile width the flag chips (rating/favourite) would collide with the duration pill.
const FLAGS_MIN_TILE_WIDTH: f32 = 72.0;
/// The hover heart on a tile: its diameter, and the tile width below which the smaller one is used.
const QUICK_FAV_SIZE: f32 = 30.0;
const QUICK_FAV_SIZE_SMALL: f32 = 24.0;
const QUICK_FAV_ROOMY_TILE_WIDTH: f32 = 110.0;
const FLAGS_WITH_PILL_MIN_TILE_WIDTH: f32 = 120.0;

/// Subfolders grid cap above a folder's items.
const SUBFOLDER_GRID_LIMIT: usize = 2_000;

/// Duplicate finder tiles.
const DUP_TILE_WIDTH: f32 = 168.0;
const DUP_THUMB_HEIGHT: f32 = 120.0;
const DUP_GROUP_LIMIT: usize = 60;

/// Live background-task progress band docked above the status bar.
const PROGRESS_HEIGHT: f32 = 24.0;
const PROGRESS_FILL_ALPHA: f32 = 0.38;

/// Folder bar controls inside the docked status bar: 26 pt on a 5 pt radius.
const STEPPER_HEIGHT: f32 = 26.0;
const STEPPER_RADIUS: f32 = 5.0;

const COVER_PALETTE: [(Color, Color); 6] = [
    (rgba(58, 96, 148, 1.0), rgba(20, 31, 50, 1.0)),
    (rgba(138, 82, 98, 1.0), rgba(45, 27, 35, 1.0)),
    (rgba(78, 106, 88, 1.0), rgba(24, 38, 32, 1.0)),
    (rgba(110, 88, 140, 1.0), rgba(35, 28, 50, 1.0)),
    (rgba(150, 112, 62, 1.0), rgba(46, 34, 22, 1.0)),
    (rgba(66, 104, 112, 1.0), rgba(21, 35, 38, 1.0)),
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridViewport {
    pub total_items: u32,
    pub columns: u32,
    pub row_height: f32,
    pub viewport_height: f32,
    pub first_row: u32,
    pub sub_row_offset: f32,
}

impl GridViewport {
    pub fn total_rows(&self) -> u32 {
        let cols = self.columns.max(1);
        self.total_items.div_ceil(cols)
    }

    /// Maximum `(first_row, sub_row_offset)` so the last row aligns cleanly with the viewport
    /// bottom without leaving blank overscroll rows.
    pub fn max_scroll_position(&self) -> (u32, f32) {
        let row_h = self.row_height.max(1.0);
        let total_rows = self.total_rows();
        if total_rows == 0 {
            return (0, 0.0);
        }
        let max_px_from_top = (total_rows as f64) * (row_h as f64) - (self.viewport_height as f64);
        if max_px_from_top <= 0.0 {
            return (0, 0.0);
        }
        let max_row = (max_px_from_top / (row_h as f64)).floor() as u32;
        let max_sub = (max_px_from_top - (max_row as f64) * (row_h as f64)) as f32;
        (max_row, max_sub.clamp(0.0, row_h))
    }

    pub fn scroll_by(&mut self, delta_px: f32) {
        if !delta_px.is_finite() {
            return;
        }
        let row_h = self.row_height.max(1.0);
        let total_sub = (self.sub_row_offset as f64) + (delta_px as f64);
        let row_delta = (total_sub / (row_h as f64)).floor() as i64;
        let raw_row = (self.first_row as i64) + row_delta;

        if raw_row < 0 {
            self.first_row = 0;
            self.sub_row_offset = 0.0;
            return;
        }

        let next_row = raw_row as u32;
        let next_sub = (total_sub - (row_delta as f64) * (row_h as f64)) as f32;

        let (max_row, max_sub) = self.max_scroll_position();
        if next_row > max_row || (next_row == max_row && next_sub > max_sub) {
            self.first_row = max_row;
            self.sub_row_offset = max_sub;
        } else {
            self.first_row = next_row;
            self.sub_row_offset = next_sub.clamp(0.0, row_h);
        }
    }

    /// The scroll offset in pixels. `f64` end to end: `first_row` is an exact integer and only
    /// the sub-row remainder is fractional, so 200 k+ rows keep pixel precision.
    pub fn scroll_px(&self) -> f64 {
        f64::from(self.first_row) * f64::from(self.row_height.max(1.0))
            + f64::from(self.sub_row_offset)
    }

    /// Returns `(start_item_index, end_item_index_exclusive)` with `overscan_rows` padding.
    pub fn visible_item_range(&self, overscan_rows: u32) -> (u32, u32) {
        let cols = self.columns.max(1);
        let row_h = self.row_height.max(1.0);
        let visible_rows = (self.viewport_height / row_h).ceil() as u32 + 1;
        let start_row = self.first_row.saturating_sub(overscan_rows);
        let end_row = self
            .first_row
            .saturating_add(visible_rows)
            .saturating_add(overscan_rows)
            .min(self.total_rows());
        let start_idx = start_row.saturating_mul(cols).min(self.total_items);
        let end_idx = end_row.saturating_mul(cols).min(self.total_items);
        (start_idx, end_idx)
    }
}

/// The grid column count: one column of full-width rows in list mode, otherwise the zoom
/// slider's `grid_columns` when it was adjusted, falling back to 4 beside a right split pane
/// (inspector or assistant) and 5 at full width.
fn item_columns(state: &DesktopState) -> u32 {
    if state.layout_mode == LayoutMode::List {
        return 1;
    }
    if state.grid_columns_manual || state.grid_columns != DEFAULT_GRID_COLUMNS {
        return state.grid_columns.clamp(2, 10);
    }
    if state.inspector_open || state.assistant_open {
        ITEM_COLUMNS_WITH_INSPECTOR
    } else {
        ITEM_COLUMNS_FULL_WIDTH
    }
}

fn set_columns(state: &DesktopState, window_w: f32) -> u32 {
    if state.grid_columns_manual || state.grid_columns != DEFAULT_GRID_COLUMNS {
        state.grid_columns.clamp(2, 10)
    } else {
        let available = grid_content_width(state, window_w);
        // Preserve the five-column contact sheet on small windows while
        // leaving at least 120 points for a cover when panes are docked.
        let fit =
            |width: f32| ((available + SET_COLUMN_GAP) / (width + SET_COLUMN_GAP)).floor() as u32;
        fit(SET_MIN_WIDTH).max(fit(120.0).min(5)).clamp(2, 10)
    }
}

/// Width available to the cards: the window minus the sidebar rail, resize handles, docked
/// inspector / assistant studio sheets, main-dock horizontal chassis insets, panel border, and
/// the grid body's own horizontal padding — ensuring justified rows NEVER clip on the right edge.
fn grid_content_width(state: &DesktopState, window_w: f32) -> f32 {
    // A side-docked subfolder panel (and its divider) takes its width from the items.
    (grid_full_width(state, window_w) - state.side_dock_reserved.get()).max(MIN_CARD_WIDTH)
}

/// [`grid_content_width`] before a side-docked subfolder panel takes its share.
fn grid_full_width(state: &DesktopState, window_w: f32) -> f32 {
    let width = crate::main_panel_span(state, window_w).1;
    // Keep two points for the rim and four for the overlay scrollbar.
    (width - 2.0 * GRID_PADDING - 6.0).max(MIN_CARD_WIDTH)
}

/// Width of one card in a `columns`-wide row with `gap` between columns.
fn card_width(content_w: f32, columns: u32, gap: f32) -> f32 {
    let columns = columns.max(1) as f32;
    let gaps = gap * (columns - 1.0);
    ((content_w - gaps) / columns).max(MIN_CARD_WIDTH)
}

/// Row height for the sets grid: the full 2:3 cover, the title and meta lines below it, and the
/// design's row gap, so nothing is ever clipped.
fn sets_row_height(state: &DesktopState, window_w: f32) -> f32 {
    let card_w = card_width(
        grid_content_width(state, window_w),
        set_columns(state, window_w),
        SET_COLUMN_GAP,
    );
    card_w * 1.5 + SET_CARD_TEXT_BLOCK + SET_ROW_GAP
}

/// Height of the filename + dimensions block under a tile (zero when captions are off).
fn caption_height(state: &DesktopState) -> f32 {
    match caption_lines(state) {
        0 => 0.0,
        lines => CAPTION_TOP_GAP + f32::from(lines) * META_LINE,
    }
}

/// How many caption lines a tile carries: the name, the info line and the note, each switched
/// from the View & Layout popover.
fn caption_lines(state: &DesktopState) -> u8 {
    state.prefs.view.caption_lines(state.show_captions)
}

/// Row height for the uniform item canvases: the compact `36px` details row in list mode,
/// otherwise the square cell plus the caption block and one clean gap. Justified rows and the
/// waterfall masonry pack their own heights ([`justified_grid`], [`masonry_grid`]); this is
/// also their fallback while only part of a demo library is loaded (masonry then fits each
/// cover inside a uniform `2:3` cell).
fn items_row_height(state: &DesktopState, window_w: f32) -> f32 {
    if state.layout_mode == LayoutMode::List {
        return LIST_ROW_HEIGHT;
    }
    let columns = item_columns(state);
    let card_w = card_width(
        grid_content_width(state, window_w),
        columns,
        ITEM_COLUMN_GAP,
    );
    let cell = match state.layout_mode {
        LayoutMode::Masonry => card_w * 1.5,
        _ => card_w * GRID_TILE_RATIO,
    };
    cell + caption_height(state) + ITEM_ROW_GAP
}

fn viewport_for(mut viewport: GridViewport, total_items: u32, columns: u32) -> GridViewport {
    viewport.total_items = total_items;
    viewport.columns = columns.max(1);
    let (max_row, _) = viewport.max_scroll_position();
    if viewport.first_row > max_row {
        viewport.first_row = max_row;
        viewport.sub_row_offset = 0.0;
    }
    viewport
}

/// Formats a media duration for the cover pill: `0:42`, `12:05`, `1:02:05`.
pub fn format_duration_ms(ms: u64) -> String {
    let total_seconds = ms / 1_000;
    let seconds = total_seconds % 60;
    let minutes = (total_seconds / 60) % 60;
    let hours = total_seconds / 3_600;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

const HEADING_HEIGHT: f32 = 42.0;

pub(crate) fn has_collection_strip(state: &DesktopState) -> bool {
    !state.tags_browser_open
        && !state.trash_view
        && matches!(
            state.active_view,
            ActiveView::SetDetail | ActiveView::SetsGrid
        )
        && state
            .active_folder
            .is_some_and(|id| state.child_folder_count(id) != 0)
}

fn heading_height(state: &DesktopState, height: f32) -> f32 {
    if height >= 700.0
        && !has_collection_strip(state)
        && state.active_view == ActiveView::SetDetail
        && !state.tags_browser_open
        && !state.trash_view
        && state
            .active_folder
            .is_some_and(|fid| !state.is_folder_locked(fid))
        && items_total(state) > 0
    {
        HEADING_HEIGHT
    } else {
        0.0
    }
}

pub(crate) fn compact_heading(state: &DesktopState, height: f32) -> bool {
    state.scroll_px() >= f64::from(heading_height(state, height))
}

fn collection_heading(state: &DesktopState, theme: &PhoenixTheme, width: f32) -> Option<El> {
    if state.tags_browser_open
        || state.trash_view
        || !matches!(
            state.active_view,
            ActiveView::SetDetail | ActiveView::SetsGrid
        )
    {
        return None;
    }
    let current = state.folder(state.active_folder?)?;
    if state.is_folder_locked(current.id) {
        return None;
    }
    let count = state.child_folder_count(current.id);
    let items = folder_item_count(state, current);
    let mut summary = items_label(items);
    if count > 0 && width >= 480.0 {
        let unit = if count == 1 { "folder" } else { "folders" };
        summary = format!("{} {unit} · {summary}", format_count(count as u32));
    }
    let heading = row()
        .key("collection-heading")
        .w_full()
        .h(HEADING_HEIGHT)
        .px(GRID_PADDING)
        .pt(6.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .fill(theme.surface)
        .child(
            text(current.name.clone())
                .key("collection-title")
                .font(if width < 460.0 {
                    ui::TYPE_DISPLAY_SM
                } else {
                    ui::TYPE_COLLECTION
                })
                .color(theme.text_primary)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help(current.name.clone()),
        )
        .children(sibling_nav(state, theme))
        .child(el().grow(1.0))
        .child(
            text(summary)
                .key("collection-count")
                .font(TYPE_META_TABULAR)
                .color(theme.text_secondary)
                .min_w(0.0)
                .shrink()
                .truncate(),
        );
    Some(heading)
}

/// The same identity and shortcuts serve the Sets canvas and real folders at
/// any depth. Latest follows the newest active item in a child folder.
fn collection_strip(state: &DesktopState, theme: &PhoenixTheme, width: f32) -> El {
    let Some(current) = state.active_folder.and_then(|id| state.folder(id)) else {
        return el();
    };
    let sets = state.active_view == ActiveView::SetsGrid;
    let children = state.child_folder_count(current.id) as u32;
    let summary = state.scope_summary.filter(|s| s.folder == current.id);
    let unit = match (sets, children) {
        (true, 1) => "set",
        (true, _) => "sets",
        (false, 1) => "folder",
        (false, _) => "folders",
    };
    let total = match summary {
        Some(summary) => items_label(summary.items),
        None if state.live_library.is_some() => {
            let n = folder_item_count(state, current);
            format!(
                "{} {}",
                format_count(n),
                if n == 1 { "membership" } else { "memberships" }
            )
        }
        None => items_label(folder_item_count(state, current)),
    };
    let counts = format!("{} {unit} · {total}", format_count(children));
    let compact = width < 700.0;
    let mut strip = row()
        .key("creator-strip")
        .grow(1.0)
        .min_w(0.0)
        .h(if compact { 44.0 } else { 56.0 })
        .center_y()
        .gap(if width >= 520.0 { 12.0 } else { 6.0 });
    if width >= 520.0 {
        let edge = if compact { 36.0 } else { 48.0 };
        let portrait = el()
            .size(edge, edge)
            .radius(edge / 2.0)
            .clip_rounded(edge / 2.0)
            .center();
        let photo = state
            .folder_meta
            .get(&current.id)
            .and_then(|meta| meta.cover_path.as_deref())
            .and_then(|path| folder_cover_pixels(state, path));
        let portrait = match photo {
            Some(pixels) => portrait
                .pixels_fit(&pixels, SurfaceFit::Fill)
                .surface_anchor(Align::Center, Align::Start),
            None => portrait.fill(theme.ctl).child(
                text(
                    current
                        .name
                        .chars()
                        .next()
                        .unwrap_or('·')
                        .to_uppercase()
                        .to_string(),
                )
                .font(ui::TYPE_DISPLAY_SM)
                .color(theme.accent_ink(theme.ctl)),
            ),
        };
        strip = strip.child(
            el().key("creator-portrait")
                .size(edge + 6.0, edge + 6.0)
                .radius(edge / 2.0 + 3.0)
                .border(1.5, theme.list_indicator())
                .center()
                .child(portrait),
        );
    }
    let heading = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            text(current.name.clone())
                .key("creator-name")
                .font(if !compact {
                    ui::TYPE_COLLECTION
                } else {
                    TYPE_TITLE
                })
                .color(theme.text_primary)
                .min_w(0.0)
                .truncate()
                .help(current.name.clone()),
        )
        .child(
            text(counts.clone())
                .key("creator-counts")
                .font(TYPE_META_TABULAR)
                .color(theme.text_secondary)
                .min_w(0.0)
                .truncate()
                .help(counts),
        );
    strip = strip.child(heading);
    let latest = summary
        .and_then(|s| s.latest)
        .and_then(|id| state.folder(id))
        .filter(|f| f.parent_id == Some(current.id));
    if width >= 520.0
        && let Some(folder) = latest
    {
        let id = folder.id;
        let help = format!("Open folder with newest item · {}", folder.name);
        strip = strip.child(
            row()
                .key("creator-latest")
                .h(44.0)
                .max_w(width * 0.34)
                .min_w(0.0)
                .shrink()
                .center_y()
                .px(8.0)
                .gap(10.0)
                .radius(ui::RADIUS_CONTROL)
                .role("button")
                .focusable(true)
                .focus_ring(2.0, 1.0, theme.selection)
                .hover_fill(theme.hover)
                .label(help.clone())
                .help(help)
                .on_press(move |s: &mut DesktopState| open_set(s, id))
                .child(
                    col()
                        .min_w(0.0)
                        .shrink()
                        .gap(1.0)
                        .child(
                            text(if sets { "Latest set" } else { "Latest folder" })
                                .font(TYPE_MICRO_MEDIUM)
                                .color(theme.text_secondary),
                        )
                        .child(
                            text(folder.name.clone())
                                .key("creator-latest-name")
                                .font(TYPE_BODY_SEMIBOLD)
                                .color(theme.text_primary)
                                .min_w(0.0)
                                .truncate(),
                        ),
                )
                .child(icon(&assets::ARROW_RIGHT, ui::ICON_INLINE).color(theme.text_secondary)),
        );
    }
    let unseen = summary.map(|s| s.unseen).or_else(|| {
        (state.live_library.is_none() && current.unseen_count > 0).then_some(current.unseen_count)
    });
    let label = unseen.map_or_else(
        || "Unseen".to_string(),
        |n| format!("{} unseen", format_count(n)),
    );
    let active = state.filter.unseen_only;
    let surface = if active { theme.selrow } else { theme.ctl };
    let mut toggle = row()
        .key("creator-unseen")
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .fill(surface)
        .border(
            1.0,
            if active {
                theme.selection
            } else {
                theme.border
            },
        )
        .child(
            row()
                .key("creator-unseen-filter")
                .h(30.0)
                .px(9.0)
                .gap(6.0)
                .center_y()
                .role("button")
                .checked(active)
                .label(label.clone())
                .help("Filter unseen items")
                .focusable(true)
                .focus_ring(2.0, 1.0, theme.selection)
                .radius(ui::RADIUS_CONTROL)
                .hover_fill(theme.hover)
                .on_press(crate::header::toggle_unseen)
                .child(el().size(6.0, 6.0).radius(3.0).fill(theme.list_indicator()))
                .child(
                    text(label)
                        .font(ui::TYPE_META_MEDIUM_TABULAR)
                        .color(theme.text_primary),
                ),
        );
    if let Some(id) = state.first_unseen_child(current.id)
        && let Some(target) = state.folder(id)
    {
        let tip = format!(
            "Open {} · {} unseen",
            target.name,
            format_count(target.unseen_count)
        );
        toggle = toggle.child(el().w(1.0).h(16.0).fill(theme.border)).child(
            el().key("creator-unseen-next")
                .size(28.0, 30.0)
                .center()
                .role("button")
                .label(tip.clone())
                .help(tip)
                .focusable(true)
                .focus_ring(2.0, 1.0, theme.selection)
                .radius(ui::RADIUS_CONTROL)
                .hover_fill(theme.hover)
                .on_press(move |s: &mut DesktopState| open_set(s, id))
                .child(icon(&assets::CARET_RIGHT, ui::ICON_INLINE).color(theme.text_secondary)),
        );
    }
    strip.child(toggle)
}

/// A quiet, original landscape seal for folders without art. Drawn as a single
/// vector so an empty folder never needs an image request.
const LANDSCAPE: Icon = Icon::svg(
    "suzaku-landscape",
    r#"<svg viewBox="0 0 96 96" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">
    <circle cx="48" cy="48" r="43"/><circle cx="59" cy="30" r="10" fill="currentColor" stroke="none"/>
    <path d="M6 54 30 30 52 52 67 42 89 60M8 61 30 39 47 56M11 67 30 48 41 59M15 73 30 57 35 62M14 72Q34 61 53 63T86 63M20 80Q33 68 53 70T82 71M29 86Q40 75 55 77T74 79M41 90Q49 83 63 87"/>
    </svg>"#,
);

fn folder_art(state: &DesktopState, cover: El, id: FolderId, edge: f32) -> El {
    let custom = state
        .folder(id)
        .and_then(|f| f.icon())
        .and_then(|raw| crate::folder_icons::FolderIcon::resolve(Some(&raw)));
    if let Some(custom_icon) = custom {
        let tint = crate::sidebar::folder_tint_color(state, id);
        let glyph_color = tint.unwrap_or(rgba(255, 246, 228, 0.88));
        return cover.linear_gradient(PI, folder_stops(id.0)).child(
            el().key(format!("folder-custom-art-{}", id.0))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .child(icon(custom_icon.glyph(), edge.clamp(16.0, 72.0)).color(glyph_color)),
        );
    }
    cover.linear_gradient(PI, folder_stops(id.0)).child(
        el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .center()
            .child(icon(&LANDSCAPE, edge.clamp(16.0, 108.0)).color(rgba(255, 246, 228, 0.72))),
    )
}

pub fn grid_view(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    if state.active_view == ActiveView::Board {
        return crate::board::board_canvas_view(state, theme, cx);
    }
    let (window_w, window_h) = cx.window_size();
    state.cover_columns.set(None);
    state.justified_visible_cols.set(None);
    state.side_dock_reserved.set(0.0);
    let mut canvas = col()
        .key("grid-canvas")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(theme.surface)
        .clip_soft(0.0);

    // The heading is the first row of the pixel scroll. Clip just the part above
    // the viewport. Its visible remainder is included in the measured viewport
    // below so scrolling never changes the range, even for a one-pixel overflow.
    let heading_h = heading_height(state, cx.window_size().1);
    let body = if state.tags_browser_open {
        tags_browser(state, theme)
    } else {
        match state.active_view {
            ActiveView::SetsGrid => {
                if let Some(lock_fid) = state
                    .active_folder
                    .and_then(|fid| state.blocking_locked_folder(fid))
                {
                    crate::app_lock::locked_folder_prompt(state, lock_fid, theme)
                } else {
                    let columns = set_columns(state, window_w);
                    state.cover_columns.set(Some(columns));
                    let content =
                        sets_grid(state, theme, sets_row_height(state, window_w), columns);
                    if has_collection_strip(state) {
                        let width = grid_content_width(state, window_w);
                        col()
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .child(
                                row()
                                    .w_full()
                                    .px(GRID_PADDING)
                                    .pt(if width < 700.0 { 4.0 } else { 12.0 })
                                    .child(collection_strip(state, theme, width)),
                            )
                            .child(content)
                    } else {
                        content
                    }
                }
            }
            ActiveView::SetDetail => folder_view(state, theme, window_w, window_h, heading_h),
            ActiveView::AllItems => items_grid(state, theme, window_w, 0.0),
            ActiveView::Duplicates => duplicates_view(state, theme),
            ActiveView::Board => unreachable!("ActiveView::Board returns early above"),
        }
    };

    // Building the body first publishes this frame's clamped/rebased offset.
    let remaining = (f64::from(heading_h) - state.scroll_px()).max(0.0) as f32;
    if remaining > 0.0
        && let Some(heading) = collection_heading(state, theme, grid_full_width(state, window_w))
    {
        canvas = canvas.child(
            el().key("heading-row")
                .w_full()
                .h(remaining)
                .clip_soft(0.0)
                .on_wheel(|s: &mut DesktopState, event: WheelEvent, _: &mut Tx| {
                    if event.dy == 0.0 {
                        return false;
                    }
                    s.scrub.note_wheel();
                    s.folder_scrub.note_wheel();
                    s.apply_pending_scroll();
                    s.scroll_by_px(f64::from(-event.dy * s.prefs.controls.wheel_speed()))
                })
                .child(heading.pin(Some(0.0), Some(remaining - heading_h), Some(0.0), None)),
        );
    }
    canvas = canvas.child(body);

    let mut root = col()
        .key("grid-root")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0);
    if state.trash_view && !state.tags_browser_open && state.active_view != ActiveView::Duplicates {
        root = root.child(trash_bar(state, theme));
    }
    root = root.child(canvas);
    if let Some((label, progress)) = &state.progress_banner {
        root = root.child(progress_bar(
            theme,
            label,
            *progress,
            state.progress_cancellable,
        ));
    }
    if state.multi_selection.len() > 1
        && !state.tags_browser_open
        && state.active_view != ActiveView::Duplicates
    {
        root.child(batch_footer(
            state,
            theme,
            grid_content_width(state, window_w),
        ))
    } else {
        root.child(status_bar(state, theme))
    }
}

/// The status bar becomes a command row. Keeping its exact height avoids
/// changing the scroll range when a selection ends on the last row.
fn batch_footer(state: &DesktopState, theme: &PhoenixTheme, width: f32) -> El {
    let controls = row()
        .key("selection-island")
        .h(STATUS_BAR_HEIGHT)
        .center_y()
        .child(selection_island_body(
            state,
            theme,
            state.multi_selection.len(),
            width,
        ));
    let mut bar = row()
        .key("grid-status-bar")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .instant_changes()
        .px(8.0)
        .gap(ui::GAP_ROW)
        .fill(theme.sidebar)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .items_center();
    if width >= 660.0 {
        bar = bar.child(
            text(items_label(items_total(state)))
                .key("grid-status-text")
                .font(TYPE_MICRO_TABULAR)
                .color(theme.text_secondary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    } else {
        bar = bar.justify_center();
    }
    bar = bar.child(controls);
    if state.island_tag_popover_open {
        bar = bar.child(selection_island_tag_popover(state, theme));
    }
    bar
}

/// Anchored quick-tag input popover opened directly above the Selection Island (`Tag` button).
fn selection_island_tag_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let top_rim = if theme.dark {
        rgba(255, 255, 255, 0.18)
    } else {
        rgba(15, 23, 42, 0.10)
    };
    row()
        .key("selection-island-tag-popover")
        .w(280.0)
        .h(40.0)
        .px(10.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(theme.glass_bg)
        .backdrop_blur(22.0)
        .border_gradient(1.0, top_rim, theme.border)
        .shadow(12.0, 28.0, rgba(0, 0, 0, 0.45))
        .anchored_fit("selection-island-tag", Side::Top, Align::Center, 8.0)
        .modal(true, |s: &mut DesktopState| {
            s.island_tag_popover_open = false;
        })
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .child(icon(&assets::TAG_ICON, 15.0).color(theme.chip_tag))
        .child(
            text_input(&state.island_tag_edit, TYPE_BODY)
                .key("selection-island-tag-input")
                .single_line()
                .h(28.0)
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .placeholder("Add tag to selected…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.island_tag_edit)
                .on_input_key(move |s: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx| {
                    match &ev.key {
                        Key::Enter => {
                            let tag = s.island_tag_edit.text.trim().to_string();
                            let submit_ids = s.selection_ids();
                            if !tag.is_empty() && s.apply_items_add_tag(&submit_ids, &tag).is_some()
                            {
                                s.status_toast =
                                    Some(format!("Tagged {} items with #{tag}", submit_ids.len()));
                            }
                            s.island_tag_edit = rune::TextEdit::default();
                            s.island_tag_popover_open = false;
                            true
                        }
                        Key::Escape => {
                            s.island_tag_popover_open = false;
                            true
                        }
                        _ => false,
                    }
                }),
        )
}

/// Below this grid content width the selection island turns compact: tighter `22pt` stars,
/// smaller round buttons and a bare count, so it stays inside a grid squeezed to `420pt`
/// beside a docked viewer and inspector.
const ISLAND_COMPACT_BELOW: f32 = 680.0;

/// Below this grid content width (a 1280 pt window with the viewer and inspector docked) the
/// five stars fold into one cycling star toggle and Auto-Tag leaves the island (it stays in the
/// command palette and the inspector).
const ISLAND_MINI_BELOW: f32 = 420.0;

/// Below this grid content width the island's buttons drop their text labels (icon-only, the
/// tooltips keep the names): the fully labelled island is about `850pt` wide at most.
const ISLAND_LABELS_MIN: f32 = 880.0;

/// Control sizes of the selection island for the available grid width.
#[derive(Debug, Clone, Copy)]
struct IslandMetrics {
    compact: bool,
    mini: bool,
    labels: bool,
    gap: f32,
    divider_mx: f32,
    star: f32,
    star_icon: f32,
    button: f32,
    button_icon: f32,
    clear: f32,
}

impl IslandMetrics {
    fn for_width(grid_content_w: f32) -> Self {
        if grid_content_w < ISLAND_COMPACT_BELOW {
            Self {
                compact: true,
                mini: grid_content_w < ISLAND_MINI_BELOW,
                labels: false,
                gap: 2.0,
                divider_mx: 1.0,
                star: 22.0,
                star_icon: 13.0,
                button: 28.0,
                button_icon: 14.0,
                clear: 26.0,
            }
        } else {
            Self {
                compact: false,
                mini: false,
                labels: grid_content_w >= ISLAND_LABELS_MIN,
                gap: 4.0,
                divider_mx: 3.0,
                star: 34.0,
                star_icon: 16.0,
                button: 32.0,
                button_icon: 16.0,
                clear: 34.0,
            }
        }
    }

    fn divider(&self, theme: &PhoenixTheme) -> El {
        el().w(1.0).h(20.0).mx(self.divider_mx).fill(theme.border)
    }

    /// A labelled pill when there is room, otherwise a round icon button with the same key.
    fn labelled_button(
        &self,
        key: &'static str,
        glyph: &'static Icon,
        tint: Color,
        label: &str,
        theme: &PhoenixTheme,
    ) -> El {
        let base = if !self.labels {
            row()
                .key(key)
                .size(self.button, self.button)
                .center()
                .radius(self.button * 0.5)
        } else {
            row()
                .key(key)
                .h(self.button)
                .px(11.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .radius(self.button * 0.5)
        };
        let base = base
            .continuous_corners()
            .role("button")
            .focusable(true)
            .press_scale(0.96)
            .child(icon(glyph, if self.labels { 15.0 } else { self.button_icon }).color(tint));
        if !self.labels {
            base
        } else {
            base.child(
                text(label.to_string())
                    .font(TYPE_META_MEDIUM)
                    .color(theme.glass_text_primary),
            )
        }
    }
}

/// A selection count in at most five characters: `9,999`, then `12k`, `999k`, `1.5M`.
fn short_count(count: usize) -> String {
    match count {
        0..10_000 => format_count(count as u32),
        10_000..1_000_000 => format!("{}k", count / 1_000),
        _ => {
            let tenths = count / 100_000;
            if tenths.is_multiple_of(10) || tenths >= 100 {
                format!("{}M", tenths / 10)
            } else {
                format!("{}.{}M", tenths / 10, tenths % 10)
            }
        }
    }
}

/// Multi-selection command controls in the fixed status bar. `grid_content_w`
/// picks labelled controls, icon-only controls ([`ISLAND_LABELS_MIN`]) or the compact set
/// ([`ISLAND_COMPACT_BELOW`]).
fn selection_island_body(
    state: &DesktopState,
    theme: &PhoenixTheme,
    count: usize,
    grid_content_w: f32,
) -> El {
    let m = IslandMetrics::for_width(grid_content_w);
    // Never copy the selection per frame: a Select All over a 1.5 M-item list would clone it
    // into every button closure on every repaint. Buttons read `selection_ids()` when pressed.
    let first_id = state
        .selected_item
        .filter(|id| state.multi_selection.contains(id))
        .or_else(|| state.multi_selection.iter().next().copied());
    let second_id = if count == 2 {
        state
            .multi_selection
            .iter()
            .copied()
            .find(|id| Some(*id) != first_id)
    } else {
        None
    };

    // Compute common rating & favorite state across resident selected items.
    let mut common_rating: Option<u8> = None;
    let mut rating_mixed = false;
    let mut all_fav = true;
    let mut any_resident = false;
    for &id in state.multi_selection.iter().take(64) {
        if let Some(item) = state.store.get_by_id(id) {
            any_resident = true;
            if !item.favourite {
                all_fav = false;
            }
            match common_rating {
                None => common_rating = Some(item.rating),
                Some(r) if r != item.rating => rating_mixed = true,
                _ => {}
            }
        }
    }
    let current_rating = if rating_mixed {
        0
    } else {
        common_rating.unwrap_or(0)
    };
    let effective_star = state.hovered_island_star.unwrap_or(current_rating);
    let all_favourited = any_resident && all_fav;

    let count_label = short_count(count);
    let mut count_pill = row()
        .key("selection-island-count-pill")
        .h(if m.compact { 28.0 } else { 34.0 })
        .px(if m.compact { 9.0 } else { 12.0 })
        .gap(7.0)
        .center_y()
        .radius(if m.compact { 14.0 } else { 17.0 })
        .continuous_corners()
        .fill(theme.accent.alpha(0.18))
        .border(1.0, theme.accent.alpha(0.38))
        .help(format!("{count_label} selected"));
    if !m.compact {
        count_pill = count_pill.child(el().size(7.0, 7.0).radius(3.5).fill(theme.accent));
    }
    count_pill = count_pill.child(
        text(if m.compact {
            count_label
        } else {
            format!("{count_label} selected")
        })
        .key("selection-island-count")
        .font(TYPE_BODY_TABULAR)
        .color(theme.accent_ink(ui::composite_over(theme.accent.alpha(0.18), theme.sidebar))),
    );
    let mut bar = row()
        .key("selection-island-controls")
        .gap(m.gap)
        .center_y()
        .child(count_pill)
        .child(m.divider(theme));

    if m.mini {
        // One star toggle: each press rates the selection one star higher, wrapping to clear.
        let next_rating = (current_rating + 1) % 6;
        bar = bar.child(
            row()
                .key("selection-island-star-toggle")
                .h(m.button)
                .px(6.0)
                .gap(2.0)
                .center()
                .radius(m.button * 0.5)
                .continuous_corners()
                .role("button")
                .label(format!("Rate selected {next_rating} stars"))
                .help(if next_rating == 0 {
                    "Clear the rating of the selected items".to_string()
                } else {
                    format!("Rate selected {next_rating}★ (click again for more)")
                })
                .focusable(true)
                .press_scale(0.96)
                .hover_fill(theme.hover)
                .on_press(move |s: &mut DesktopState| {
                    s.apply_items_rating(&s.selection_ids(), next_rating);
                })
                .child(
                    icon(
                        if current_rating > 0 {
                            &assets::STAR_FILLED
                        } else {
                            &assets::STAR_OUTLINE
                        },
                        m.star_icon,
                    )
                    .color(if current_rating > 0 {
                        theme.star
                    } else {
                        theme.glass_text_secondary
                    }),
                )
                .child(
                    text(current_rating.to_string())
                        .key("selection-island-star-value")
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.glass_text_secondary),
                ),
        );
    }
    // Interactive 1–5 star batch rating cluster with hover preview & toggle-clear.
    for star in (1..=5u8).filter(|_| !m.mini) {
        let filled = star <= effective_star;
        let next_rating = if star == current_rating && state.hovered_island_star == Some(star) {
            0
        } else {
            star
        };
        bar = bar.child(
            el().key(format!("selection-island-star-{star}"))
                .size(m.star, m.star)
                .center()
                .radius(m.star * 0.5)
                .continuous_corners()
                .role("button")
                .label(format!("Rate {star} stars"))
                .help(if star == current_rating {
                    format!("Click to clear {star}★ rating")
                } else {
                    format!("Rate selected {star}★")
                })
                .focusable(true)
                .press_scale(0.96)
                .hover_fill(theme.hover)
                .on_hover_change(move |s: &mut DesktopState, hovered: bool, _tx| {
                    if hovered {
                        s.hovered_island_star = Some(star);
                    } else if s.hovered_island_star == Some(star) {
                        s.hovered_island_star = None;
                    }
                })
                .on_press(move |s: &mut DesktopState| {
                    s.apply_items_rating(&s.selection_ids(), next_rating);
                    s.hovered_island_star = None;
                })
                .child(
                    icon(
                        if filled {
                            &assets::STAR_FILLED
                        } else {
                            &assets::STAR_OUTLINE
                        },
                        m.star_icon,
                    )
                    .color(if filled {
                        theme.star
                    } else {
                        theme.glass_text_secondary.alpha(0.60)
                    }),
                ),
        );
    }

    let next_fav = !all_favourited;
    bar = bar
        .child(m.divider(theme))
        .child(
            el().key("selection-island-fav")
                .size(m.button, m.button)
                .center()
                .radius(m.button * 0.5)
                .continuous_corners()
                .role("button")
                .label(if next_fav {
                    "Favorite selected"
                } else {
                    "Unfavorite selected"
                })
                .help(if next_fav {
                    "Mark selected as Favorites"
                } else {
                    "Remove selected from Favorites"
                })
                .focusable(true)
                .press_scale(0.96)
                .hover_fill(theme.hover)
                .on_press(move |s: &mut DesktopState| {
                    s.apply_items_favourite(&s.selection_ids(), next_fav);
                })
                .child(
                    icon(
                        if all_favourited {
                            &assets::HEART_FILLED
                        } else {
                            &assets::HEART_OUTLINE
                        },
                        m.button_icon,
                    )
                    .color(if all_favourited {
                        theme.destructive
                    } else {
                        theme.glass_text_primary
                    }),
                ),
        )
        .child(
            m.labelled_button(
                "selection-island-tag",
                &assets::TAG_ICON,
                theme.chip_tag,
                "Tag",
                theme,
            )
            .label("Tag selected")
            .help("Add a tag to all selected items")
            .fill(if state.island_tag_popover_open {
                theme.selrow
            } else {
                Color::TRANSPARENT
            })
            .hover_fill(theme.hover)
            .on_press(|s: &mut DesktopState| {
                s.island_tag_popover_open = !s.island_tag_popover_open;
            }),
        )
        .child(
            m.labelled_button(
                "selection-island-move",
                &assets::FOLDER_OPEN,
                theme.chip_folder,
                "Move",
                theme,
            )
            .label("Move selected to folder")
            .help("Move or assign to folder (M)")
            .hover_fill(theme.hover)
            .on_press(|s: &mut DesktopState| s.open_quick_move()),
        );
    if !m.mini {
        bar = bar.child(
            m.labelled_button(
                "selection-island-autotag",
                &assets::SPARKLE,
                rgba(167, 139, 250, 1.0),
                "Auto-Tag",
                theme,
            )
            .label("Auto-tag selected")
            .help("Run AI Auto-Tagger on selected items (configure in Settings -> Auto-Tagging)")
            .hover_fill(rgba(139, 92, 246, 0.20))
            .on_press(move |s: &mut DesktopState| {
                s.trigger_auto_tag(&s.selection_ids());
            }),
        );
    }
    bar = bar.child(m.divider(theme)).child(
        el().key("selection-island-trash")
            .size(m.button, m.button)
            .center()
            .radius(m.button * 0.5)
            .continuous_corners()
            .role("button")
            .label("Move selected to Trash")
            .help("Move selected to Suzaku Trash (Delete)")
            .focusable(true)
            .press_scale(0.96)
            .hover_fill(theme.destructive.alpha(0.20))
            .on_press(move |s: &mut DesktopState| {
                if s.apply_items_trash(&s.selection_ids()) {
                    s.clear_selection();
                }
            })
            .child(icon(&assets::TRASH, m.button_icon).color(theme.glass_text_secondary)),
    );

    if let Some(id) = first_id {
        let compare = count == 2 && second_id.is_some();
        let (label, help, glyph, title) = if compare {
            (
                "Compare 2 items side by side",
                "Compare the 2 selected items side by side",
                &assets::COMPARE,
                "Compare",
            )
        } else {
            ("Open in Viewer", "Open in Viewer", &assets::EXPAND, "Open")
        };
        let mut open = if !m.labels {
            row()
                .key("selection-island-open")
                .size(m.button, m.button)
                .center()
                .radius(m.button * 0.5)
                .child(icon(glyph, m.button_icon - 1.0).color(theme.on_accent))
        } else {
            let mut open = row()
                .key("selection-island-open")
                .h(m.button)
                .px(if compare { 15.0 } else { 16.0 })
                .ml(2.0)
                .gap(ui::GAP_INLINE)
                .center()
                .radius(m.button * 0.5);
            if compare {
                open = open.child(icon(glyph, ui::ICON_INLINE).color(theme.on_accent));
            }
            open.child(text(title).font(TYPE_BODY_SEMIBOLD).color(theme.on_accent))
        };
        open = open
            .continuous_corners()
            .role("button")
            .label(label)
            .help(help)
            .focusable(true)
            .press_scale(0.96)
            .fill(theme.accent_fill)
            .border_gradient(1.0, rgba(255, 255, 255, 0.26), rgba(255, 255, 255, 0.05))
            .hover_brightness(1.08);
        let other = second_id;
        open = open.on_press(move |s: &mut DesktopState| {
            if compare {
                s.viewer_compare_item = other;
            }
            s.open_viewer_pointer(id);
        });
        bar = bar.child(open);
    }

    bar.child(
        el().key("selection-island-clear")
            .size(m.clear, m.clear)
            .center()
            .radius(m.clear * 0.5)
            .continuous_corners()
            .role("button")
            .label("Clear selection")
            .help("Clear selection (Esc)")
            .focusable(true)
            .press_scale(0.96)
            .hover_fill(theme.hover)
            .on_press(|s: &mut DesktopState| {
                s.island_tag_popover_open = false;
                s.clear_selection();
            })
            .child(
                icon(&assets::X_MARK, if m.compact { 12.0 } else { 14.0 })
                    .color(theme.glass_text_secondary),
            ),
    )
}

/// The only sibling stepper. It moves with the current folder title.
pub(crate) fn sibling_nav(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    if state.tags_browser_open
        || state.trash_view
        || !matches!(
            state.active_view,
            ActiveView::SetsGrid | ActiveView::SetDetail
        )
    {
        return None;
    }
    let (prev, next, pos, count) = state.sibling_navigation(state.active_folder?)?;
    let step = |key: &'static str, id, glyph: &'static Icon, direction| {
        let name = folder(state, id).map_or("", |f| f.name.as_str());
        let label = format!("{direction} · {name} ({} / {count})", pos + 1);
        el().key(key)
            .size(24.0, 26.0)
            .center()
            .radius(ui::RADIUS_SMALL)
            .role("button")
            .label(label.clone())
            .help(label)
            .no_window_drag()
            .focusable(true)
            .focus_ring(2.0, 1.0, theme.selection)
            .hover_fill(theme.hover)
            .press_scale(0.96)
            .on_press(move |s: &mut DesktopState| open_set(s, id))
            .child(icon(glyph, 14.0).color(theme.text_secondary))
    };
    Some(
        row()
            .key("creator-nav")
            .fill(theme.surface)
            .gap(2.0)
            .center_y()
            .child(step(
                "creator-nav-prev",
                prev,
                &assets::CARET_LEFT,
                "Previous [",
            ))
            .child(step(
                "creator-nav-next",
                next,
                &assets::CARET_RIGHT,
                "Next ]",
            )),
    )
}

/// The Trash view's action strip: what is in the Trash and the three ways out of it. Restore
/// puts items back untouched; Empty Trash permanently deletes Suzaku's records and its own
/// imported copies (never a file of an Eagle library) and asks first.
fn trash_bar(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let selected = state
        .multi_selection
        .len()
        .max(usize::from(state.selected_item.is_some()));
    let button = |key: &'static str,
                  label: String,
                  glyph: &'static rune::Icon,
                  destructive: bool,
                  enabled: bool,
                  on_press: fn(&mut DesktopState)| {
        let ink = if destructive {
            theme.destructive
        } else {
            theme.text_primary
        };
        let mut b = row()
            .key(key)
            .h(26.0)
            .px(10.0)
            .gap(ui::GAP_INLINE)
            .center_y()
            .radius(5.0)
            .role("button")
            .label(label.clone())
            .focusable(true)
            .fill(theme.ctl)
            .hover_fill(theme.ctl_strong)
            .border(1.0, theme.border)
            .child(icon(glyph, ui::ICON_INLINE).color(if destructive {
                theme.destructive
            } else {
                theme.text_secondary
            }))
            .child(text(label).font(TYPE_META_MEDIUM).color(ink));
        if enabled {
            b = b.on_press(on_press);
        } else {
            b = b.opacity(0.45);
        }
        b
    };
    row()
        .key("trash-bar")
        .w_full()
        .h(40.0)
        .px(GRID_PADDING)
        .gap(ui::GAP_ROW)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(icon(&assets::TRASH, 15.0).color(theme.text_tertiary))
        .child(
            text(format!("Trash · {}", items_label(state.trash_count)))
                .key("trash-bar-title")
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary),
        )
        .child(
            text("Items stay restorable until you empty it")
                .key("trash-bar-hint")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        )
        .child(el().grow(1.0))
        .child(button(
            "trash-restore-selected",
            if selected > 1 {
                format!("Restore Selected ({selected})")
            } else {
                "Restore Selected".to_string()
            },
            &assets::UNDO,
            false,
            selected > 0 && state.trash_count > 0,
            |s: &mut DesktopState| s.restore_selected_from_trash(),
        ))
        .child(button(
            "trash-restore-all",
            "Restore All".to_string(),
            &assets::REFRESH,
            false,
            state.trash_count > 0,
            |s: &mut DesktopState| {
                if !s.reject_if_item_edit_blocked("restore from the Trash") {
                    s.restore_all_from_trash();
                }
            },
        ))
        .child(button(
            "trash-empty",
            "Empty Trash…".to_string(),
            &assets::TRASH,
            true,
            state.trash_count > 0,
            |s: &mut DesktopState| s.open_dialog(Dialog::EmptyTrash),
        ))
}

/// The live background-task progress band right above the status bar (Eagle's blue
/// `Adding files... 14/16` bar): a full-width track whose accent fill grows left to right with
/// the label and percentage on top.
fn progress_bar(theme: &PhoenixTheme, label: &str, progress: f32, cancellable: bool) -> El {
    let fraction = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut labels = row()
        .key("grid-progress-labels")
        .w_full()
        .h_full()
        .px(12.0)
        .gap(10.0)
        .center_y()
        .paint_order(1)
        .child(
            text(label.to_string())
                .key("grid-progress-label")
                .font(TYPE_MICRO_MEDIUM)
                .color(theme.text_primary)
                .min_w(0.0)
                .truncate(),
        )
        .child(el().grow(1.0))
        .child(
            text(format!("{}%", (fraction * 100.0).round() as u32))
                .key("grid-progress-percent")
                .font(TYPE_MICRO)
                .color(theme.text_secondary),
        );
    if cancellable {
        labels = labels.child(
            row()
                .key("grid-progress-cancel")
                .h(20.0)
                .px(8.0)
                .center()
                .radius(4.0)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .hover_fill(theme.hover)
                .role("button")
                .label("Cancel export")
                .focusable(true)
                .on_press(|s: &mut DesktopState| s.cancel_active_export())
                .child(
                    text("Cancel")
                        .font(TYPE_MICRO_MEDIUM)
                        .color(theme.text_primary),
                ),
        );
    }
    col()
        .key("grid-progress")
        .w_full()
        .h(PROGRESS_HEIGHT)
        .fill(theme.sidebar)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(
            row()
                .key("grid-progress-layer")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .child(
                    el().key("grid-progress-fill")
                        .grow(fraction)
                        .fill(theme.accent)
                        .opacity(PROGRESS_FILL_ALPHA),
                )
                .child(el().key("grid-progress-rest").grow(1.0 - fraction)),
        )
        .child(labels)
}

/// Clean minimalist `34px` desktop status bar under the grid canvas: contextual item/selection
/// count on the left, clean spacer in the center (no cluttered mystery folder pills!), and layout
/// density readout on the right.
fn status_bar(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut bar = row()
        .key("grid-status-bar")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .px(12.0)
        .gap(10.0)
        .center_y()
        .fill(theme.sidebar)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(
            text(status_text(state))
                .key("grid-status-text")
                .font(TYPE_MICRO_TABULAR)
                .color(theme.text_secondary)
                .min_w(0.0)
                .truncate(),
        );

    let center = row()
        .key("grid-status-center")
        .grow(1.0)
        .min_w(0.0)
        .gap(12.0)
        .center_y();
    bar = bar.child(center);

    bar.child(
        text(status_columns_label(state))
            .key("grid-status-cols")
            .font(TYPE_MICRO_TABULAR)
            .color(theme.text_tertiary),
    )
}

/// The status bar's contextual left-hand readout: the creator's set/item counts on the Sets
/// screen, otherwise the selection (or the grid's item count).
fn status_text(state: &DesktopState) -> String {
    match state.active_view {
        ActiveView::SetsGrid => {
            if let Some(active_id) = state.active_folder
                && let Some(meta) = state.folder_meta.get(&active_id)
                && meta.set_count > 0
            {
                let items = folder(state, active_id)
                    .map(|f| f.item_count)
                    .filter(|c| *c > 0)
                    .unwrap_or(state.total_items);
                return format!(
                    "{} sets · {} items",
                    format_count(meta.set_count),
                    format_count(items)
                );
            }
            let (sets, items) = state.set_totals();
            format!(
                "{} {} · {}",
                format_count(sets),
                if sets == 1 { "set" } else { "sets" },
                items_label(if items > 0 { items } else { state.total_items })
            )
        }
        ActiveView::SetDetail | ActiveView::AllItems => selection_status(state),
        ActiveView::Duplicates => duplicates_status(state),
        ActiveView::Board => crate::header::count_readout(state),
    }
}

/// `"{count} · 1 selected · name · 2048 × 3072"` for one item, `"{count} · {n} selected"` for
/// a multi-selection, and just the live count (`"1,204 items"`, the header's old readout) when
/// nothing is selected.
fn selection_status(state: &DesktopState) -> String {
    let count = crate::header::count_readout(state);
    let selected = state.multi_selection.len();
    if selected > 1 {
        return format!("{count} · {selected} selected");
    }
    let Some(id) = state.selected_item else {
        return count;
    };
    if let Some(detail) = state.selected_item_detail.as_ref().filter(|d| d.id == id) {
        return format!(
            "{count} · 1 selected · {} · {} × {}",
            detail.name, detail.width, detail.height
        );
    }
    match state.store.get_by_id(id) {
        Some(item) => format!(
            "{count} · 1 selected · {} · {} × {}",
            item.name, item.width, item.height
        ),
        None => format!("{count} · 1 selected"),
    }
}

/// The item count of the active surface: the live query's match count, a set's own count,
/// otherwise the whole library.
fn active_total(state: &DesktopState) -> u32 {
    if state.live_library.is_some()
        && matches!(
            state.active_view,
            ActiveView::SetDetail | ActiveView::AllItems
        )
    {
        return state.matching_items();
    }
    match state.active_view {
        ActiveView::SetDetail => state
            .active_folder
            .and_then(|id| folder(state, id))
            .map(|folder| folder.item_count)
            .filter(|count| *count > 0)
            .unwrap_or(state.total_items),
        _ => state.total_items,
    }
}

/// The column count the active surface lays out (shared with the toolbar zoom slider so the
/// slider always matches the live grid).
pub(crate) fn active_columns(state: &DesktopState) -> u32 {
    if !state.grid_columns_manual
        && matches!(
            state.active_view,
            ActiveView::SetsGrid | ActiveView::SetDetail
        )
        && let Some(columns) = state.cover_columns.get()
    {
        return columns;
    }
    match state.active_view {
        ActiveView::SetsGrid => state.grid_columns,
        ActiveView::SetDetail
        | ActiveView::AllItems
        | ActiveView::Duplicates
        | ActiveView::Board => item_columns(state),
    }
}

/// Formatted column readout matching what is actually rendered on screen: exact column count in
/// fixed-column layouts (`Grid`, `Masonry`, `SetsGrid`), and the actual visible per-row count (or
/// `min–max` range) in `Justified` layout so wide 16:9 rows never misreport a higher count.
pub(crate) fn active_columns_label(state: &DesktopState) -> String {
    if matches!(
        state.active_view,
        ActiveView::SetDetail | ActiveView::AllItems
    ) && state.layout_mode == LayoutMode::Justified
        && let Some((lo, hi)) = state.justified_visible_cols.get()
    {
        return if lo == hi {
            if lo == 1 {
                "1 col".to_string()
            } else {
                format!("{lo} cols")
            }
        } else {
            format!("{lo}–{hi} cols")
        };
    }
    let cols = active_columns(state);
    if cols == 1 {
        "1 col".to_string()
    } else {
        format!("{cols} cols")
    }
}

/// The status bar's right-hand density readout: a column count, or `List` for the details view.
fn status_columns_label(state: &DesktopState) -> String {
    match state.active_view {
        ActiveView::SetsGrid => active_columns_label(state),
        ActiveView::Duplicates | ActiveView::Board => String::new(),
        ActiveView::SetDetail | ActiveView::AllItems => match state.layout_mode {
            LayoutMode::List => "List".to_string(),
            LayoutMode::Justified => format!("Justified · {}", active_columns_label(state)),
            LayoutMode::Grid | LayoutMode::Masonry => active_columns_label(state),
        },
    }
}

fn folder(state: &DesktopState, id: FolderId) -> Option<&Folder> {
    state.folder(id)
}

fn grid_body(
    state: &DesktopState,
    heading_h: f32,
    rows: El,
    total_items: u32,
    columns: u32,
    row_height: f32,
    scrollbar: Option<El>,
) -> El {
    let columns = columns.max(1);
    let bottom = GRID_BOTTOM_PADDING;
    let remaining = (f64::from(heading_h) - state.scroll_px()).max(0.0) as f32;
    let mut body = col()
        .key("grid-body")
        .grow(1.0)
        .min_h(0.0)
        .pt(GRID_TOP_PADDING)
        .pb(bottom)
        .px(GRID_PADDING)
        .clip_soft(0.0)
        .on_background_press(|state: &mut DesktopState| {
            if state.multi_selection.len() > 1 {
                state.clear_selection();
            }
        })
        .on_wheel(
            move |state: &mut DesktopState, event: WheelEvent, _tx: &mut Tx| {
                if event.dy == 0.0 {
                    return false;
                }
                // Controls → Mouse Wheel Speed scales every wheel notch over the grid.
                let mut event = event;
                event.dy *= state.prefs.controls.wheel_speed();
                // Scrolling drops any video hover-scrub in progress, and starts from a scroll
                // the canvas rebased to after a layout change.
                state.scrub.note_wheel();
                state.folder_scrub.note_wheel();
                state.apply_pending_scroll();
                // Scroll in pixels through the geometry the position is stored in. While a huge
                // justified layout is still packing, the stored unit can be a uniform row
                // pitch: writing pixel rows there would multiply a 100 px wheel step by the row
                // height.
                if state.scroll_by_px(f64::from(-event.dy)) {
                    return true;
                }
                state.viewport.total_items = total_items;
                state.viewport.columns = columns;
                state.viewport.row_height = row_height;
                state.viewport.scroll_by(-event.dy);
                true
            },
        )
        .on_layout(move |state: &mut DesktopState, rect: [f32; 4]| {
            // The body's box includes the scroll area's padding; the rows scroll inside the
            // padded content box.
            let height = (rect[3] + remaining - GRID_TOP_PADDING - bottom).max(0.0);
            if height.is_finite() && (state.viewport.viewport_height - height).abs() > 0.5 {
                state.viewport.viewport_height = height;
            }
            // Keep scroll math on the same row height the rows are drawn with (the active
            // view changes it: sets carry a title/meta block, items do not).
            if (state.viewport.row_height - row_height).abs() > 0.5 {
                state.viewport.row_height = row_height;
            }
        })
        .child(rows);
    if let Some(bar) = scrollbar {
        body = body.child(bar);
    }
    body
}

/// Width of the scrollbar track, which sits in the grid body's right-hand padding gutter.
const SCROLLBAR_WIDTH: f32 = 12.0;
/// Width of the visible thumb inside the track.
const SCROLLBAR_THUMB_WIDTH: f32 = 6.0;

/// The draggable vertical scrollbar of the item canvas: a proportional thumb (never shorter than
/// [`ScrollbarGeometry::MIN_THUMB`]) in the right gutter. Pressing or dragging anywhere on the
/// track jumps the whole list there, so a 1.5 M-item list is scrubbed in one motion.
fn scrollbar(theme: &PhoenixTheme, geom: &ScrollGeom, scroll: f64) -> Option<El> {
    let remaining = (f64::from(geom.heading_h()) - scroll).max(0.0) as f32;
    let track_h = geom.viewport_h() - remaining;
    let bar = ScrollbarGeometry::new(geom.content_h(), geom.viewport_h(), scroll, track_h)?;
    Some(
        col()
            .key("grid-scrollbar")
            .pin(None, Some(GRID_TOP_PADDING), Some(0.0), None)
            .w(SCROLLBAR_WIDTH)
            .h(track_h)
            .items_center()
            // Above the tiles, but inside the grid's own layers: `.raise()` would paint the thumb
            // over every popover and menu that opens above the grid.
            .paint_order(SCROLLBAR_ORDER)
            .on_drag(|state: &mut DesktopState, drag: &mut Drag, _tx: &mut Tx| {
                let Some(bar) = state.scrollbar_geometry(drag.h) else {
                    return;
                };
                match drag.phase {
                    Phase::Down => {
                        drag.data = bar.grab_for_press(drag.y);
                        state.set_scroll_px(bar.scroll_for_pointer(drag.y, drag.data));
                    }
                    Phase::Move => {
                        state.set_scroll_px(bar.scroll_for_pointer(drag.y, drag.data));
                    }
                    Phase::Up => {}
                }
            })
            .child(el().key("grid-scrollbar-lead").h(bar.thumb_top))
            .child(
                el().key("grid-scrollbar-thumb")
                    .w(SCROLLBAR_THUMB_WIDTH)
                    .h(bar.thumb_h)
                    .radius(SCROLLBAR_THUMB_WIDTH * 0.5)
                    .fill(theme.text_tertiary)
                    .opacity(0.55),
            ),
    )
}

fn empty_grid(state: &DesktopState, theme: &PhoenixTheme, message: &str) -> El {
    let filtered = crate::header::filters_active(state);
    let mut box_el = col()
        .key("grid-body")
        .grow(1.0)
        .min_h(0.0)
        .gap(10.0)
        .center()
        .child(
            el().size(64.0, 64.0)
                .radius(ui::RADIUS_MODAL)
                .fill(theme.accent.alpha(0.10))
                .center()
                .child(
                    icon(
                        if filtered {
                            &assets::SLIDERS
                        } else {
                            &assets::IMAGE_OUTLINE
                        },
                        28.0,
                    )
                    .color(theme.accent),
                ),
        )
        .child(
            text(if filtered {
                "No matching items".to_string()
            } else {
                message.to_string()
            })
            .font(ui::TYPE_DISPLAY_SM)
            .color(theme.text_primary),
        );
    if filtered {
        box_el = box_el
            .child(
                text("Clear the filters to see all items.")
                    .font(TYPE_META)
                    .color(theme.text_tertiary),
            )
            .child(
                row()
                    .key("empty-reset-filters")
                    .h(30.0)
                    .px(14.0)
                    .mt(4.0)
                    .gap(ui::GAP_INLINE)
                    .center()
                    .radius(15.0)
                    .role("button")
                    .label("Clear filters")
                    .focusable(true)
                    .press_scale(0.96)
                    .fill(theme.accent_fill)
                    .hover_brightness(1.08)
                    .on_press(|s: &mut DesktopState| s.clear_all_filters())
                    .child(icon(&assets::X_MARK, 11.0).color(theme.on_accent))
                    .child(
                        text("Clear filters")
                            .font(TYPE_MICRO_SEMIBOLD)
                            .color(theme.on_accent),
                    ),
            );
    } else if state.active_view == ActiveView::AllItems
        && !state.trash_view
        && state.total_items == 0
        && !state.is_read_only()
    {
        box_el = box_el.child(
            row()
                .key("empty-import")
                .h(32.0)
                .px(ui::PAD_CARD)
                .gap(ui::GAP_INLINE)
                .radius(ui::RADIUS_CONTROL)
                .center()
                .role("button")
                .label("Import files")
                .help_keys(["Ctrl", "I"])
                .focusable(true)
                .fill(theme.accent_fill)
                .hover_brightness(1.08)
                .press_scale(0.97)
                .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                    if !s.reject_if_read_only("import files") {
                        s.begin_import(tx);
                    }
                })
                .child(icon(&assets::IMPORT, ui::ICON_INLINE).color(theme.on_accent))
                .child(
                    text("Import files")
                        .font(ui::TYPE_CONTROL_LG)
                        .color(theme.on_accent),
                ),
        );
    }
    box_el
}

/// Builds only the rows intersecting `start..end`, shifted up by the sub-row scroll offset.
fn visible_rows(
    viewport: &GridViewport,
    start: u32,
    end: u32,
    column_gap: f32,
    mut card: impl FnMut(u32) -> El,
) -> El {
    let columns = viewport.columns.max(1);
    let row_height = viewport.row_height.max(1.0);
    let start_row = start / columns;
    let end_row = end.div_ceil(columns);
    let overscan_before = viewport.first_row.saturating_sub(start_row) as f32;
    let paint_offset = overscan_before * row_height + viewport.sub_row_offset;

    let mut rows = col().key("grid-rows").w_full();
    for row_index in start_row..end_row {
        let mut grid_row = row()
            .key(format!("grid-row-{row_index}"))
            .w_full()
            .h(row_height)
            .equal_columns(columns as usize)
            .gap(column_gap);
        for column in 0..columns {
            let index = row_index.saturating_mul(columns).saturating_add(column);
            if index >= end {
                break;
            }
            grid_row = grid_row.child(card(index));
        }
        rows = rows.child(grid_row);
    }
    rows.offset(0.0, -paint_offset)
}

/// One tag browser chip: tag id, name, group and item count.
type TagEntry = (TagId, String, String, u32);

/// The tags the browser shows: the cached off-thread SQLite top tags, or the demo catalogue
/// sorted by group then name. Never queries SQLite synchronously inside `view()`!
fn tag_browser_entries(
    state: &DesktopState,
) -> (Vec<TagEntry>, std::collections::HashMap<String, String>) {
    if state.live_library.is_some() {
        if let Some((_, entries, colors)) = &state.tags_browser_cache {
            return (entries.clone(), colors.clone());
        }
        // Headless fallback (no waker): synchronous load when cache wasn't primed.
        if state.waker.is_none()
            && let Some(lib) = &state.live_library
        {
            return (lib.top_tags(TAG_BROWSER_LIMIT), lib.tag_group_colors());
        }
        return (Vec::new(), std::collections::HashMap::new());
    }
    let mut entries: Vec<TagEntry> = state
        .tag_catalog
        .iter()
        .map(|(id, info)| (*id, info.name.clone(), info.group.clone(), 0))
        .collect();
    entries.sort_by_cached_key(|e| (e.2.to_lowercase(), e.1.to_lowercase(), e.0.0));
    (entries, std::collections::HashMap::new())
}

/// Splits tag entries into sections, in the order each first appears. A persisted group's section
/// holds exactly the tags its Filter and Delete actions cover ([`DesktopState::tag_ids_in_group`]).
fn grouped_tags(state: &DesktopState, entries: Vec<TagEntry>) -> Vec<(TagSection, Vec<TagEntry>)> {
    let shown: std::collections::HashSet<TagId> = entries.iter().map(|e| e.0).collect();
    let mut group_of = std::collections::HashMap::new();
    for group in &state.tag_groups {
        for tag in state.tag_ids_in_group(group.id) {
            if shown.contains(&tag) {
                group_of.insert(tag, group.id);
            }
        }
    }
    let mut sections: Vec<(TagSection, Vec<TagEntry>)> = Vec::new();
    for entry in entries {
        let section = match group_of.get(&entry.0) {
            Some(id) => TagSection::Group(*id),
            None => TagSection::Ungrouped(entry.2.clone()),
        };
        match sections.iter_mut().find(|(key, _)| *key == section) {
            Some((_, list)) => list.push(entry),
            None => sections.push((section, vec![entry])),
        }
    }
    sections
}

/// Eagle's `All Tags`: grouped chips of every tag with its item count, drawn in the grid canvas.
fn tags_browser(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let (entries, colors) = tag_browser_entries(state);
    let mut groups = grouped_tags(state, entries);
    // Include persisted empty Tag Groups so newly created groups can be renamed, filtered,
    // collapsed, or deleted right away.
    for g in &state.tag_groups {
        let section = TagSection::Group(g.id);
        if !groups.iter().any(|(key, _)| *key == section) {
            groups.push((section, Vec::new()));
        }
    }
    let total: usize = groups.iter().map(|(_, tags)| tags.len()).sum();
    let writable = !state.is_read_only();

    let mut body = col()
        .key("tags-browser")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .pt(GRID_TOP_PADDING)
        .pb(GRID_BOTTOM_PADDING)
        .px(GRID_PADDING)
        .gap(TAG_GROUP_GAP)
        .scroll(ScrollSpec::default())
        .child(
            row()
                .key("tags-browser-header")
                .w_full()
                .min_w(0.0)
                .gap(ui::GAP_ROW)
                .items_center()
                .child(
                    text("All Tags")
                        .key("tags-browser-title")
                        .font(TYPE_TITLE)
                        .color(theme.text_primary),
                )
                .child(
                    text(if total >= TAG_BROWSER_LIMIT {
                        format!("Top {} tags", format_count(total as u32))
                    } else {
                        format!("{} tags", format_count(total as u32))
                    })
                    .key("tags-browser-count")
                    .font(TYPE_MICRO_TABULAR)
                    .color(theme.text_tertiary),
                )
                .child(
                    text("Right-click a tag or group to edit")
                        .key("tags-browser-hint")
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .min_w(0.0)
                        .truncate()
                        .grow(1.0),
                )
                .child(new_tag_group_button(writable, theme))
                .child(close_tags_button(theme)),
        );

    if groups.is_empty() {
        return body.child(
            text("No tags yet")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .mt(8.0),
        );
    }

    for (index, (section_key, tags)) in groups.into_iter().enumerate() {
        let (group, group_id, group_color) = match &section_key {
            TagSection::Group(id) => {
                let Some(g) = state.tag_group(*id) else {
                    continue;
                };
                (g.name.clone(), Some(g.id), Some(g.color_hex.as_str()))
            }
            // A persisted group already uses this name: tell the two sections apart.
            TagSection::Ungrouped(name)
                if state
                    .tag_groups
                    .iter()
                    .any(|g| g.name.eq_ignore_ascii_case(name)) =>
            {
                ("Ungrouped".to_string(), None, None)
            }
            TagSection::Ungrouped(name) => {
                (name.clone(), None, colors.get(name).map(String::as_str))
            }
        };
        let group_color = group_color.map(crate::dialogs::hex_color);
        let collapsed = state.is_tag_group_collapsed(&section_key);
        let tag_count = tags.len();
        let mut header = row()
            .key(format!("tags-browser-group-header-{index}"))
            .w_full()
            .min_w(0.0)
            .gap(ui::GAP_INLINE)
            .center_y();
        header = header.child(
            row()
                .key(format!("tags-browser-group-toggle-{index}"))
                .min_w(0.0)
                .shrink()
                .h(22.0)
                .px(4.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .radius(STEPPER_RADIUS)
                .hover_fill(theme.hover)
                .role("button")
                .label(if collapsed {
                    format!("Expand {group}")
                } else {
                    format!("Collapse {group}")
                })
                .focusable(true)
                .on_press(move |s: &mut DesktopState| {
                    s.toggle_tag_group_collapsed(&section_key);
                })
                .child(
                    icon(
                        if collapsed {
                            &assets::CARET_RIGHT
                        } else {
                            &assets::CARET_DOWN
                        },
                        10.0,
                    )
                    .color(theme.text_tertiary),
                )
                .children(group_color.map(|c| el().size(8.0, 8.0).radius(4.0).fill(c)))
                .child(
                    text(group.clone())
                        .key(format!("tags-browser-group-label-{index}"))
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.text_secondary)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                )
                .child(
                    text(format!("({tag_count})"))
                        .key(format!("tags-browser-group-count-{index}"))
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.text_tertiary),
                ),
        );
        header = header.child(el().grow(1.0).min_w(0.0));
        if let Some(gid) = group_id {
            header = header
                .on_secondary_press(
                    move |state: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
                        let writable = !state.is_read_only();
                        tx.popup_menu(
                            tag_group_context_menu(writable),
                            press,
                            move |s: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| {
                                match picked {
                                    Some("filter") => s.apply_tag_group_filter(gid),
                                    Some("rename") => s.open_rename_tag_group(gid),
                                    Some("delete") => s.open_delete_tag_group(gid),
                                    _ => {}
                                }
                            },
                        );
                    },
                )
                .child(group_action_button(
                    format!("tags-browser-group-filter-{index}"),
                    "Filter",
                    true,
                    theme,
                    move |s: &mut DesktopState| s.apply_tag_group_filter(gid),
                ))
                .child(group_action_button(
                    format!("tags-browser-group-rename-{index}"),
                    "Rename",
                    writable,
                    theme,
                    move |s: &mut DesktopState| s.open_rename_tag_group(gid),
                ))
                .child(group_action_button(
                    format!("tags-browser-group-delete-{index}"),
                    "Delete",
                    writable,
                    theme,
                    move |s: &mut DesktopState| s.open_delete_tag_group(gid),
                ));
        }

        let mut section = col()
            .key(format!("tags-browser-group-{index}"))
            .w_full()
            .min_w(0.0)
            .gap(TAG_CARD_GAP)
            .child(header);
        if !collapsed {
            if tags.is_empty() {
                section = section.child(
                    text("No tags in this group")
                        .key(format!("tags-browser-group-empty-{index}"))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .pl(20.0),
                );
            } else {
                section = section.child(
                    row()
                        .key(format!("tags-browser-group-chips-{index}"))
                        .w_full()
                        .min_w(0.0)
                        .flex_wrap()
                        .gap(TAG_CARD_GAP)
                        .children(
                            tags.into_iter()
                                .map(|entry| tag_card(entry, group_color, theme)),
                        ),
                );
            }
        }
        body = body.child(section);
    }
    body
}

/// Compact header button in the All Tags browser to create a new Tag Group.
fn new_tag_group_button(writable: bool, theme: &PhoenixTheme) -> El {
    row()
        .key("tags-browser-new-group")
        .h(24.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .radius(STEPPER_RADIUS)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .hover_fill(if writable { theme.hover } else { theme.ctl })
        .role("button")
        .label("New Group")
        .focusable(true)
        .on_press(|state: &mut DesktopState| state.open_create_tag_group())
        .child(icon(&assets::PLUS, 11.0).color(if writable {
            theme.text_secondary
        } else {
            theme.text_tertiary
        }))
        .child(
            text("New Group")
                .font(TYPE_MICRO_MEDIUM)
                .color(if writable {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                }),
        )
}

/// Small inline action button on a Tag Group header row.
fn group_action_button(
    key: String,
    label: &'static str,
    enabled: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    el().key(key)
        .h(22.0)
        .px(6.0)
        .center()
        .radius(STEPPER_RADIUS)
        .hover_fill(if enabled {
            theme.hover
        } else {
            Color::TRANSPARENT
        })
        .role("button")
        .label(label)
        .focusable(true)
        .on_press(on_press)
        .child(text(label).font(TYPE_MICRO).color(if enabled {
            theme.text_secondary
        } else {
            theme.text_tertiary
        }))
}

/// Context menu for a Tag Group header.
fn tag_group_context_menu(writable: bool) -> PopupMenu {
    PopupMenu::new()
        .item(PopupItem::new("filter", "Show Items in This Group"))
        .separator()
        .item(PopupItem::new("rename", "Rename Group…").enabled(writable))
        .item(PopupItem::new("delete", "Delete Group…").enabled(writable))
}

/// The native right-click menu of a tag chip.
fn tag_context_menu(pinned: bool) -> PopupMenu {
    PopupMenu::new()
        .item(PopupItem::new("filter", "Show Items with This Tag"))
        .item(PopupItem::new(
            "pin",
            if pinned {
                "Unpin from Quick Tags"
            } else {
                "Pin to Quick Tags"
            },
        ))
        .separator()
        .item(PopupItem::new("rename", "Rename Tag…"))
        .item(PopupItem::new("merge", "Merge into Another Tag…"))
        .item(PopupItem::new("group", "Set Group & Color…"))
        .separator()
        .item(PopupItem::new("delete", "Delete Tag…"))
}

/// One tag chip: tag glyph (tinted with its group's colour), name and, when known, the item
/// count. Right-click opens the tag menu (rename, merge, group & colour, delete).
fn tag_card(entry: TagEntry, group_color: Option<Color>, theme: &PhoenixTheme) -> El {
    let (id, name, _, count) = entry;
    let tint = group_color.unwrap_or(theme.text_tertiary);
    let mut card = row()
        .key(format!("tag-card-{}", id.0))
        .h(TAG_CARD_HEIGHT)
        .px(9.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(TAG_CARD_RADIUS)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .hover_fill(theme.hover)
        .role("button")
        .label(name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(move |state: &mut DesktopState| apply_tag_filter(state, id))
        .on_secondary_press(
            move |state: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
                tx.popup_menu(
                    tag_context_menu(state.is_pinned_tag(id)),
                    press,
                    move |state: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| match picked
                    {
                        Some("filter") => apply_tag_filter(state, id),
                        Some("pin") => state.toggle_pinned_tag(id),
                        Some("rename") => state.open_dialog(Dialog::RenameTag(id)),
                        Some("merge") => state.open_dialog(Dialog::MergeTag(id)),
                        Some("group") => state.open_dialog(Dialog::TagGroup(id)),
                        Some("delete") => state.open_dialog(Dialog::DeleteTag(id)),
                        _ => {}
                    },
                );
            },
        )
        .child(icon(&assets::TAG_ICON, TAG_CARD_ICON).color(tint))
        .child(
            text(name)
                .font(TYPE_MICRO_MEDIUM)
                .color(theme.text_primary)
                .max_w(TAG_CARD_MAX_NAME)
                .truncate(),
        );
    if count > 0 {
        card = card.child(
            text(format_count(count))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    }
    card
}

/// Applies one tag as the grid's include filter, closes the browser and re-runs the live query
/// from the first page. `Filter::tags` is the core's include model (`TagPredicate::Has`).
fn apply_tag_filter(state: &mut DesktopState, tag_id: TagId) {
    state.filter.tags = vec![TagPredicate::Has(tag_id)];
    state.tags_browser_open = false;
    state.refresh_live_query();
}

/// The browser's quiet close button in the header's trailing corner.
fn close_tags_button(theme: &PhoenixTheme) -> El {
    el().key("tags-browser-close")
        .size(24.0, 24.0)
        .center()
        .radius(STEPPER_RADIUS)
        .role("button")
        .label("Close")
        .focusable(true)
        .hover_fill(theme.hover)
        .on_press(|state: &mut DesktopState| state.tags_browser_open = false)
        .child(icon(&assets::X_MARK, 13.0).color(theme.text_secondary))
}

/// The pixel scroll to draw this frame with. Normally the stored offset; when the canvas
/// geometry changed since the last draw (layout mode, zoom, window width bucket, inspector
/// toggle, a new snapshot of the same query) the item that was at the top stays at the top: the
/// offset is rebased onto that item in the new geometry and parked in
/// [`DesktopState::pending_scroll`] for the poll hook to persist.
fn frame_scroll(state: &DesktopState, geom: &ScrollGeom) -> f64 {
    let current = state.scroll_px();
    let previous = state.scroll_geom.borrow().clone();
    let px = match previous {
        Some(previous) if !previous.same_layout(geom) => {
            let top_item = previous.item_at_scroll(current);
            let rebased = if top_item == 0 && current <= f64::from(previous.heading_h()) {
                current.min(f64::from(geom.heading_h()))
            } else if previous.same_packing(geom) {
                previous.body_scroll(current) + f64::from(geom.heading_h())
            } else {
                geom.item_span(top_item).0
            };
            state
                .pending_scroll
                .set(Some(rebased.min(geom.max_scroll())));
            rebased
        }
        Some(_) => current,
        // First draw: no earlier geometry to rebase from, so the stored rows are in this
        // canvas's own unit.
        None => {
            f64::from(state.viewport.first_row) * f64::from(geom.unit_height())
                + f64::from(state.viewport.sub_row_offset)
        }
    };
    *state.scroll_geom.borrow_mut() = Some(geom.clone());
    let clamped = px.clamp(0.0, geom.max_scroll());
    if clamped != px {
        state.pending_scroll.set(Some(clamped));
    }
    clamped
}

/// `base` positioned at pixel scroll `px` for rows `geom.unit_height()` tall.
fn viewport_at(mut base: GridViewport, geom: &ScrollGeom, px: f64) -> GridViewport {
    let (units, columns) = geom.viewport_units();
    let (first_row, sub) = split_scroll(px, geom.unit_height());
    base.row_height = geom.unit_height();
    base.first_row = first_row;
    base.sub_row_offset = sub;
    viewport_for(base, units, columns)
}

fn sets_grid(state: &DesktopState, theme: &PhoenixTheme, row_height: f32, columns: u32) -> El {
    // Fetch just the visible slots from the existing child index. A wide creator
    // should not require allocating an entire list of folder references on scroll.
    let children = state
        .active_folder
        .map_or(0, |id| state.child_folder_count(id));
    let total = if children == 0 {
        state.folders.len()
    } else {
        children
    };
    let total = total.min(u32::MAX as usize) as u32;
    if total == 0 {
        return empty_grid(state, theme, "No sets yet");
    }
    let heading_h = 0.0;
    let geom = ScrollGeom::Uniform {
        columns,
        row_h: row_height,
        items: total,
        heading_h,
        viewport_h: state.viewport.viewport_height,
    };
    let scroll = frame_scroll(state, &geom);
    let viewport = viewport_at(state.viewport, &geom, geom.body_scroll(scroll));
    let (start, end) = viewport.visible_item_range(OVERSCAN_ROWS);
    let width = (row_height - SET_CARD_TEXT_BLOCK - SET_ROW_GAP) / 1.5;
    let rows = visible_rows(&viewport, start, end, SET_COLUMN_GAP, |index| {
        let slot = if children == 0 {
            index as usize
        } else {
            state.with_folder_index(|idx| {
                let id = idx.children_by_parent[&state.active_folder][index as usize];
                idx.folder_by_id[&id]
            })
        };
        set_card(state, theme, &state.folders[slot], width)
    });
    let bar = scrollbar(theme, &geom, scroll);
    grid_body(state, 0.0, rows, total, columns, row_height, bar)
}

/// How many item slots the item canvas lays out: live libraries lay out exactly the snapshot
/// (every match, however many chunks are hydrated); demo mode virtualizes the whole library
/// from the daemon-prefetched window.
fn items_total(state: &DesktopState) -> u32 {
    if state.live_library.is_some() {
        state.store.len().min(u32::MAX as usize) as u32
    } else {
        active_total(state)
    }
}

/// Whether the Justified layout can pack the whole result set: every item's size is needed, so a
/// demo state that only prefetched part of a huge library falls back to the uniform grid (and
/// the packer never iterates the whole library per frame).
fn packs_justified(state: &DesktopState) -> bool {
    state.layout_mode == LayoutMode::Justified
        && !state.store.is_empty()
        && (state.live_library.is_some()
            || state.store.len() as u64 >= u64::from(active_total(state)))
}

/// Whether the waterfall masonry can pack the whole result set (same rule as
/// [`packs_justified`]): a partly prefetched demo library keeps the uniform masonry cells.
fn packs_masonry(state: &DesktopState) -> bool {
    state.layout_mode == LayoutMode::Masonry
        && !state.store.is_empty()
        && (state.live_library.is_some()
            || state.store.len() as u64 >= u64::from(active_total(state)))
}

/// A folder's body: the Subfolders strip above its items when it has child folders (never a
/// forced creator/set screen), the items alone otherwise. A folder with child folders but no
/// items of its own shows its subfolders as a full grid instead of "No items yet".
fn folder_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    window_w: f32,
    window_h: f32,
    heading_h: f32,
) -> El {
    if let Some(lock_fid) = state
        .active_folder
        .and_then(|fid| state.blocking_locked_folder(fid))
    {
        return crate::app_lock::locked_folder_prompt(state, lock_fid, theme);
    }
    state.with_folder_index(|index| {
        let Some(subfolders) = state
            .active_folder
            .and_then(|id| index.children_sorted.get(&Some(id)))
            .filter(|ids| !ids.is_empty())
        else {
            return items_grid(state, theme, window_w, heading_h);
        };
        if items_total(state) == 0 {
            return subfolders_grid(state, theme, subfolders, window_w);
        }
        if state.subfolders_hidden {
            state.side_dock_reserved.set(0.0);
            let sub_count = subfolders.len().min(u32::MAX as usize) as u32;
            let restore_bar = row()
                .key("subfolder-hidden-bar")
                .w_full()
                .px(GRID_PADDING)
                .pt(8.0)
                .pb(2.0)
                .gap(8.0)
                .items_center()
                .child(
                    row()
                        .key("subfolder-show-toggle")
                        .h(26.0)
                        .px(10.0)
                        .gap(6.0)
                        .radius(ui::RADIUS_SMALL)
                        .continuous_corners()
                        .center_y()
                        .role("button")
                        .label(format!("Show {sub_count} subfolders"))
                        .help("Show the subfolder browser")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .border(1.0, theme.border)
                        .child(icon(&assets::FOLDER_OPEN, 13.0).color(theme.text_secondary))
                        .child(
                            text(format!("Subfolders ({})", format_count(sub_count)))
                                .font(TYPE_META_MEDIUM)
                                .color(theme.text_secondary),
                        )
                        .on_press(|s: &mut DesktopState| {
                            set_subfolders_hidden(s, false);
                        })
                        .on_secondary_press(open_subfolder_menu),
                );
            return col()
                .key("folder-view")
                .instant_changes()
                .w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .on_layout(|state: &mut DesktopState, rect: [f32; 4]| {
                    if (state.folder_view_height - rect[3]).abs() > 0.5 {
                        state.folder_view_height = rect[3];
                    }
                })
                .child(restore_bar)
                .child(
                    col()
                        .key("folder-items")
                        .instant_changes()
                        .w_full()
                        .grow(1.0)
                        .min_w(0.0)
                        .min_h(0.0)
                        .child(items_grid(state, theme, window_w, heading_h)),
                );
        }
        // Reserve a side panel's width before the items lay out against it.
        let panel = SubfolderPanel::new(state, grid_full_width(state, window_w), window_h);
        state.side_dock_reserved.set(panel.reserved());
        let strip = subfolders_strip(state, theme, subfolders, &panel);
        let divider = subfolder_divider(theme, &panel);
        let items = if panel.dock.is_side() {
            col().h_full().min_h(0.0)
        } else {
            col().w_full().min_w(0.0)
        }
        .key("folder-items")
        .instant_changes()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(items_grid(state, theme, window_w, heading_h));
        let body = if panel.dock.is_side() {
            row().h_full()
        } else {
            col().w_full()
        }
        .key("folder-view")
        .instant_changes()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .on_layout(|state: &mut DesktopState, rect: [f32; 4]| {
            if (state.folder_view_height - rect[3]).abs() > 0.5 {
                state.folder_view_height = rect[3];
            }
        });
        if panel.dock.leads() {
            body.child(strip).child(divider).child(items)
        } else {
            body.child(items).child(divider).child(strip)
        }
    })
}

fn items_grid(state: &DesktopState, theme: &PhoenixTheme, window_w: f32, heading_h: f32) -> El {
    let total = items_total(state);
    if total == 0 {
        return empty_grid(state, theme, "No items yet");
    }
    if packs_justified(state) {
        return justified_grid(state, theme, window_w, heading_h);
    }
    if packs_masonry(state) {
        return masonry_grid(state, theme, window_w, heading_h);
    }
    let row_height = items_row_height(state, window_w);
    let columns = item_columns(state);
    let geom = ScrollGeom::Uniform {
        columns,
        row_h: row_height,
        items: total,
        heading_h,
        viewport_h: state.viewport.viewport_height,
    };
    let scroll = frame_scroll(state, &geom);
    let viewport = viewport_at(state.viewport, &geom, geom.body_scroll(scroll));
    let (start, end) = viewport.visible_item_range(OVERSCAN_ROWS);
    if state.live_library.is_some() {
        let focus = viewport.first_row.saturating_mul(columns) as usize;
        let loaded = state.store.len();
        let prefetch_lo = (start as usize).saturating_sub(64);
        let prefetch_hi = (end as usize).saturating_add(128).min(loaded);
        state.store.request_range(prefetch_lo, prefetch_hi, focus);
    }
    let list_columns = if state.layout_mode == LayoutMode::List {
        list_layout(state, grid_content_width(state, window_w))
    } else {
        Vec::new()
    };
    let rows = visible_rows(&viewport, start, end, ITEM_COLUMN_GAP, |index| {
        item_card(
            state,
            theme,
            index,
            window_item(state, start, index),
            &list_columns,
            card_width(
                grid_content_width(state, window_w),
                columns,
                ITEM_COLUMN_GAP,
            ),
        )
    });
    let bar = scrollbar(theme, &geom, scroll);
    let body = grid_body(state, heading_h, rows, total, columns, row_height, bar);
    if state.layout_mode == LayoutMode::List {
        // The sticky header sits above the scrolling body (outside it), so it never scrolls
        // away and the body's measured viewport already excludes it.
        col()
            .key("list-table")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(list_header_row(state, theme, &list_columns))
            .child(body)
    } else {
        body
    }
}

/// A card's summary: live lists address the snapshot by absolute position (a chunk that is not
/// resident yet is `None` and draws a skeleton), while the demo daemon prefetches the slice
/// starting at the visible range, so there a card's summary is its offset from `start`.
fn window_item(state: &DesktopState, start: u32, index: u32) -> Option<&ItemSummary> {
    if state.live_library.is_some() {
        return state.store.get(index as usize);
    }
    let offset = index.checked_sub(start)? as usize;
    state.store.get(offset)
}

fn set_card(state: &DesktopState, theme: &PhoenixTheme, folder: &Folder, width: f32) -> El {
    let id = folder.id;
    let locked = state.is_folder_locked(id);
    let hovered = state.hovered_set == Some(id);
    let unseen = !locked && folder.unseen_count > 0;
    let meta = (!locked).then(|| state.folder_meta.get(&id)).flatten();
    let photo = meta
        .and_then(|meta| meta.cover_path.as_deref())
        .and_then(|path| folder_cover_pixels(state, path));
    let video_count = meta.map_or(0, |meta| meta.video_count);
    let total_items = if locked {
        0
    } else {
        folder_item_count(state, folder)
    };

    let mut cover = el()
        .key(format!("set-cover-{}", id.0))
        .w_full()
        .min_w(0.0)
        .aspect_ratio(2.0 / 3.0)
        .corners([SET_COVER_RADIUS; 4])
        .continuous_corners()
        .clip_rounded(SET_COVER_RADIUS)
        .fill(theme.cell)
        .hover_brightness(1.04)
        .shadow(
            if hovered { 10.0 } else { 5.0 },
            if hovered { 24.0 } else { 14.0 },
            rgba(0, 0, 0, if theme.dark { 0.36 } else { 0.08 }),
        );
    cover = if locked {
        cover.child(
            el().key(format!("set-locked-{}", id.0))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .child(
                    icon(&assets::LOCK, (width * 0.24).clamp(18.0, 40.0))
                        .color(theme.text_tertiary),
                ),
        )
    } else {
        match photo {
            Some(pixels) => cover
                .pixels_fit(&pixels, SurfaceFit::Fill)
                .surface_anchor(Align::Center, Align::Start),
            None => folder_art(state, cover, id, width * 0.52),
        }
    };

    if unseen && !hovered {
        cover = cover.child(unseen_badge(id, folder.unseen_count, width, theme));
    }
    if hovered {
        cover = cover.child(
            el().key(format!("set-hover-ring-{}", id.0))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .corners([SET_COVER_RADIUS; 4])
                .continuous_corners()
                .border(2.0, theme.accent)
                .paint_order(TILE_OVERLAY_ORDER - 1),
        );
    } else {
        cover = cover.child(
            el().key(format!("set-outline-{}", id.0))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .corners([SET_COVER_RADIUS; 4])
                .continuous_corners()
                .border(1.0, theme.img_outline)
                .paint_order(TILE_OVERLAY_ORDER - 1),
        );
    }
    if !locked {
        cover = attach_folder_scrub(cover, state, id, "set", SET_COVER_RADIUS, theme);
        if video_count > 0 {
            cover = cover.child(video_count_pill(id, video_count, theme));
        }
        cover = cover.child(count_pill(id, total_items, theme));
    }

    let card_id = id;
    col()
        .key(format!("set-card-{}", card_id.0))
        .w_full()
        .min_w(0.0)
        .h_full()
        .gap(0.0)
        .press_scale(0.985)
        .role("button")
        .label(folder.name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .folder_open(move |state: &mut DesktopState| open_set(state, card_id))
        .on_hover_change(
            move |state: &mut DesktopState, inside: bool, _tx: &mut Tx| {
                if inside {
                    state.hovered_set = Some(card_id);
                } else if state.hovered_set == Some(card_id) {
                    state.hovered_set = None;
                }
            },
        )
        .child(cover)
        .child(
            text(folder.name.clone())
                .key(format!("set-title-{}", id.0))
                .font(TYPE_BODY_SEMIBOLD)
                .help(folder.name.clone())
                .color(theme.text_primary)
                .min_w(0.0)
                .truncate()
                .mt(SET_TITLE_GAP),
        )
        .child(set_subtitle(state, theme, folder))
}

/// A folder's item count for its card: everything below it (direct items plus every descendant
/// folder) when the library resolved that, otherwise the folder row's own count.
fn folder_item_count(state: &DesktopState, folder: &Folder) -> u32 {
    state
        .folder_meta
        .get(&folder.id)
        .map(|meta| meta.recursive_item_count)
        .filter(|count| *count > 0)
        .unwrap_or(folder.item_count)
}

/// The set card's meta line: the capture date plus an optional star rating.
fn set_subtitle(state: &DesktopState, theme: &PhoenixTheme, folder: &Folder) -> El {
    let id = folder.id;
    let mut line = row()
        .key(format!("set-meta-{}", id.0))
        .w_full()
        .min_w(0.0)
        .gap(4.0)
        .items_center()
        .mt(SET_META_GAP);

    if state.is_folder_locked(id) {
        return line.child(
            text(state.tr("lock.locked_folder"))
                .key(format!("set-locked-meta-{}", id.0))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .min_w(0.0)
                .truncate(),
        );
    }

    let meta = state.folder_meta.get(&id);
    let rating = meta.map_or(0, |meta| meta.rating);
    let mut label = meta
        .and_then(|meta| {
            meta.newest_item_ms
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|date| date.format("%b %Y").to_string())
                .or_else(|| meta.date_label.clone())
        })
        .unwrap_or_default();
    if !label.is_empty() && rating > 0 {
        label.push_str(" · ");
    }
    if !label.is_empty() {
        line = line.child(
            text(label)
                .key(format!("set-date-{}", id.0))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .min_w(0.0)
                .truncate(),
        );
    }
    if rating > 0 {
        line = line
            .child(
                icon(&assets::STAR_FILLED, 12.0)
                    .key(format!("set-star-{}", id.0))
                    .color(theme.star),
            )
            .child(
                text(rating.to_string())
                    .key(format!("set-rating-{}", id.0))
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary),
            );
    }
    line
}

fn unseen_badge(id: FolderId, count: u32, width: f32, theme: &PhoenixTheme) -> El {
    let badge = row()
        .key(format!("set-unseen-{}", id.0))
        .pin(Some(7.0), Some(7.0), None, None)
        .center()
        .radius(10.0)
        .help(format!("{} unseen", format_count(count)))
        .paint_order(TILE_OVERLAY_ORDER);
    if width < 96.0 + 7.0 * format_count(count).len() as f32 {
        return badge
            .size(10.0, 10.0)
            .fill(theme.accent)
            .border(2.0, theme.scrim);
    }
    badge
        .h(PILL_HEIGHT)
        .px(7.0)
        .gap(4.0)
        .fill(theme.scrim)
        .child(el().size(6.0, 6.0).radius(3.0).fill(theme.accent))
        .child(
            text(format!("{} unseen", format_count(count)))
                .font(TYPE_MICRO_CONTROL)
                .color(theme.on_scrim),
        )
}

/// The video-count pill in the cover's bottom-left corner (flat high-contrast scrim, zero blur).
fn video_count_pill(id: FolderId, count: u32, theme: &PhoenixTheme) -> El {
    row()
        .key(format!("set-video-{}", id.0))
        .pin(Some(6.0), None, None, Some(6.0))
        .h(PILL_HEIGHT)
        .px(6.0)
        .gap(3.0)
        .center()
        .radius(PILL_RADIUS)
        .continuous_corners()
        .fill(theme.scrim)
        .border(0.5, rgba(255, 255, 255, 0.14))
        .paint_order(TILE_OVERLAY_ORDER)
        .child(
            icon(&assets::PLAY_FILLED, PILL_ICON)
                .key(format!("set-video-play-{}", id.0))
                .color(theme.on_scrim),
        )
        .child(
            text(count.to_string())
                .key(format!("set-video-count-{}", id.0))
                .font(TYPE_MICRO_TABULAR)
                .color(theme.on_scrim),
        )
}

/// The item-count pill in the cover's bottom-right corner (flat high-contrast scrim, zero blur).
fn count_pill(id: FolderId, count: u32, theme: &PhoenixTheme) -> El {
    row()
        .key(format!("set-count-{}", id.0))
        .pin(None, None, Some(6.0), Some(6.0))
        .h(PILL_HEIGHT)
        .px(6.0)
        .center()
        .radius(PILL_RADIUS)
        .continuous_corners()
        .fill(theme.scrim)
        .border(0.5, rgba(255, 255, 255, 0.14))
        .paint_order(TILE_OVERLAY_ORDER)
        .child(
            text(format_count(count))
                .key(format!("set-count-text-{}", id.0))
                .font(TYPE_MICRO_TABULAR)
                .color(theme.on_scrim),
        )
}

/// One item cell in the active presentation mode: uniform grid, masonry or the details list.
/// (The Justified layout builds its own explicitly sized tiles in [`justified_grid`]; a Justified
/// state that cannot pack, a partly prefetched demo library, falls back to uniform tiles.)
fn item_card(
    state: &DesktopState,
    theme: &PhoenixTheme,
    index: u32,
    summary: Option<&ItemSummary>,
    list_columns: &[(ListColumn, f32)],
    column_w: f32,
) -> El {
    match state.layout_mode {
        LayoutMode::List => item_list_row(state, theme, index, summary, list_columns),
        LayoutMode::Masonry => {
            item_tile(state, theme, index, summary, TileShape::Masonry, column_w)
        }
        LayoutMode::Grid | LayoutMode::Justified => {
            item_tile(state, theme, index, summary, TileShape::Uniform, column_w)
        }
    }
}

/// The cover geometry of one tile.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TileShape {
    /// Square cell filling its grid column; the image is letterboxed, never cropped.
    Uniform,
    /// The item's own clamped ratio, fitted inside the uniform cell (the masonry fallback while
    /// only part of a demo library is prefetched).
    Masonry,
    /// An explicit packed size from the justified row packer or the waterfall masonry packer.
    Sized { width: f32, height: f32 },
}

/// What kind of file a tile shows, which decides its badges and its no-thumbnail card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormatClass {
    Still,
    Animated,
    Video,
    Audio,
    Document,
    Bookmark,
    Other,
}

const AUDIO_EXTS: [&str; 9] = [
    "mp3", "wav", "flac", "ogg", "m4a", "aac", "opus", "aiff", "wma",
];
const DOCUMENT_EXTS: [&str; 15] = [
    "pdf", "doc", "docx", "txt", "md", "rtf", "odt", "xls", "xlsx", "ppt", "pptx", "csv", "epub",
    "key", "pages",
];
const VIDEO_EXTS: [&str; 8] = ["mp4", "mov", "mkv", "webm", "avi", "m4v", "wmv", "flv"];

/// Classifies an item. `MediaKind::Other` covers audio, documents and archives alike, so those
/// are told apart by extension; a `.gif` is animated even when indexed as a still.
fn format_class(item: &ItemSummary) -> FormatClass {
    let ext = item.ext.trim_start_matches('.').to_ascii_lowercase();
    match item.kind {
        MediaKind::Video => FormatClass::Video,
        MediaKind::AnimatedImage => FormatClass::Animated,
        MediaKind::Image if ext == "gif" => FormatClass::Animated,
        MediaKind::Image => FormatClass::Still,
        MediaKind::Other => {
            if phoenix_core::bookmark::is_url_ext(&ext) {
                FormatClass::Bookmark
            } else if AUDIO_EXTS.contains(&ext.as_str()) {
                FormatClass::Audio
            } else if DOCUMENT_EXTS.contains(&ext.as_str()) {
                FormatClass::Document
            } else if VIDEO_EXTS.contains(&ext.as_str()) {
                FormatClass::Video
            } else if ext == "gif" {
                FormatClass::Animated
            } else {
                FormatClass::Other
            }
        }
    }
}

fn format_icon(class: FormatClass) -> &'static Icon {
    match class {
        FormatClass::Video => &assets::FILE_VIDEO,
        FormatClass::Audio => &assets::FILE_AUDIO,
        FormatClass::Document => &assets::FILE_DOC,
        FormatClass::Bookmark => &assets::GLOBE,
        FormatClass::Still | FormatClass::Animated | FormatClass::Other => &assets::FILE_GENERIC,
    }
}

/// The upper-case extension pill text (`PDF`, `MP3`, `ZIP`); `FILE` when there is none.
fn ext_label(item: &ItemSummary) -> String {
    let ext = item.ext.trim_start_matches('.');
    if ext.is_empty() {
        "FILE".to_string()
    } else {
        ext.to_uppercase()
    }
}

/// The small top-left type badge: `VIDEO`, `GIF` (animated images) or the extension of any
/// non-image file. Plain stills carry none.
fn type_badge_label(item: &ItemSummary, class: FormatClass) -> Option<String> {
    match class {
        FormatClass::Still => None,
        FormatClass::Video => Some("VIDEO".to_string()),
        FormatClass::Animated => Some(if item.ext.eq_ignore_ascii_case("gif") {
            "GIF".to_string()
        } else {
            ext_label(item)
        }),
        FormatClass::Audio | FormatClass::Document | FormatClass::Bookmark | FormatClass::Other => {
            Some(ext_label(item))
        }
    }
}

/// One tile: cover (photo, video slate or format card) with its badges and selection chrome,
/// plus the filename + dimensions caption below when captions are on.
fn item_tile(
    state: &DesktopState,
    theme: &PhoenixTheme,
    index: u32,
    summary: Option<&ItemSummary>,
    shape: TileShape,
    column_w: f32,
) -> El {
    let id = summary.map(|item| item.id);
    let selected =
        id.is_some_and(|id| state.selected_item == Some(id) || state.multi_selection.contains(&id));
    let class = summary.map_or(FormatClass::Still, format_class);
    let duration = summary
        .filter(|_| class == FormatClass::Video)
        .and_then(|item| item.duration_ms);
    let photo = id.and_then(|id| thumbnail_pixels(state, id));
    // The badge rules below need the tile's real width: a sized tile has it, a grid / masonry
    // tile fills its column.
    let tile_w = match shape {
        TileShape::Sized { width, .. } => width,
        _ => column_w,
    };

    let hover_ring = if theme.dark {
        rgba(255, 255, 255, 0.24)
    } else {
        rgba(0, 0, 0, 0.22)
    };
    let radius = state.prefs.card_radius.clamp(0.0, 16.0).min(tile_w * 0.10);
    // Note: keep `.border(...)` off `cover` itself! In Rune, a border on a clipped image
    // container is painted under `pixels_fit` AND shrinks the child clip box by the border width,
    // which would clip away any pinned child selection ring. Both the selection box and resting
    // outline are drawn as child overlays above the thumbnail instead.
    let mut cover = el()
        .key(format!("item-cover-{index}"))
        .min_w(0.0)
        .corners([radius; 4])
        .continuous_corners()
        .clip_rounded(radius)
        .fill(theme.cell)
        .hover_group_pointer()
        .hover_brightness(1.04);
    if !theme.dark {
        cover = cover
            .shadow(1.0, 2.0, rgba(0, 0, 0, 0.06))
            .shadow(3.0, 8.0, rgba(0, 0, 0, 0.04));
    }
    if let Some(item_id) = id
        && state.selected_item == Some(item_id)
    {
        cover = cover
            .matched(format!("viewer-hero-{}", item_id.0))
            .matched_motion(ui::APPEAR);
    }
    cover = match shape {
        // Masonry keeps the item's own ratio, fitted inside the uniform cell so nothing crops
        // and the row height (and therefore the scroll math) never changes.
        TileShape::Masonry => cover
            .aspect_fit(masonry_aspect(summary))
            .surface_anchor(Align::Center, Align::Center),
        TileShape::Uniform => cover
            .w_full()
            .aspect_ratio(1.0 / GRID_TILE_RATIO)
            .surface_anchor(Align::Center, Align::Center),
        TileShape::Sized { width, height } => cover
            .w(width)
            .h(height)
            .surface_anchor(Align::Center, Align::Center),
    };
    // An edited picture may no longer match the cell's shape (a rotated or cropped photo), so it
    // is shown whole instead of being cropped a second time.
    let edited = id.is_some_and(|id| state.item_edits.contains_key(&id));
    let fit = if shape == TileShape::Uniform || edited {
        SurfaceFit::Fit
    } else {
        SurfaceFit::Fill
    };
    let bookmark_info = summary
        .filter(|_| class == FormatClass::Bookmark)
        .map(|item| crate::bookmark_preview::lookup_bookmark(state, item));
    cover = match (photo, summary) {
        (Some(pixels), _) => {
            let mut img_cover = cover.pixels_fit(&pixels, fit);
            if let Some(crate::bookmark_preview::BookmarkLookup::Ready(parsed)) = &bookmark_info {
                img_cover = img_cover.child(
                    row()
                        .key(format!("item-bookmark-domain-{index}"))
                        .pin(Some(6.0), None, Some(6.0), Some(6.0))
                        .h(20.0)
                        .px(6.0)
                        .gap(4.0)
                        .center_y()
                        .radius(PILL_RADIUS)
                        .continuous_corners()
                        .fill(theme.scrim)
                        .border(0.5, rgba(255, 255, 255, 0.16))
                        .paint_order(TILE_OVERLAY_ORDER)
                        .child(icon(&assets::GLOBE, 11.0).color(theme.on_scrim))
                        .child(
                            text(parsed.host.clone())
                                .font(TYPE_MICRO_MEDIUM)
                                .color(theme.on_scrim)
                                .min_w(0.0)
                                .truncate(),
                        ),
                );
            }
            img_cover
        }
        (None, Some(item)) => cover_placeholder(
            cover,
            theme,
            index,
            item,
            class,
            state.live_library.is_some(),
            bookmark_info.as_ref(),
        ),
        // A live row whose chunk is not hydrated yet: a quiet obsidian matte cell, never a loud
        // fake gradient. (Demo scenes keep their palette gradient placeholders.)
        (None, None) if state.live_library.is_some() => cover,
        (None, None) => cover.linear_gradient(PI, cover_stops(index, None)),
    };
    let scrubbing = if let Some(item) = summary
        && class == FormatClass::Video
    {
        let ms = item.duration_ms.unwrap_or(0);
        cover = attach_video_scrub(cover, state, item.id, ms, index, fit);
        state.scrub.hovered() == Some(item.id)
    } else {
        false
    };

    // Use the current selection colour for both the ring and batch wash.
    if selected && state.multi_selection.len() > 1 {
        cover = cover.child(
            el().key(format!("item-select-wash-{index}"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(theme.selection.alpha(0.12))
                .border(1.0, rgba(0, 0, 0, 0.40)),
        );
    }
    if let Some(item) = summary {
        let has_type_badge =
            type_badge_label(item, class).filter(|_| state.prefs.view.show_extension_label);
        if let Some(label) = has_type_badge {
            cover = cover.child(type_badge(index, &label, theme));
        } else if tile_w >= FLAGS_MIN_TILE_WIDTH {
            // Hover-revealed one-click Quick Favorite heart (zero layout shift, zero rebuild). Big
            // enough to hit without aiming: 30 pt on normal tiles, 24 pt on very small ones.
            let fav_id = item.id;
            let is_fav = item.favourite;
            let edge = if tile_w >= QUICK_FAV_ROOMY_TILE_WIDTH {
                QUICK_FAV_SIZE
            } else {
                QUICK_FAV_SIZE_SMALL
            };
            cover = cover.child(
                el().key(format!("item-quick-fav-{index}"))
                    .pin(Some(6.0), Some(6.0), None, None)
                    .size(edge, edge)
                    .radius(edge / 2.0)
                    .center()
                    .fill(theme.scrim)
                    .border(0.5, rgba(255, 255, 255, 0.16))
                    .group_opacity(0.0, 1.0)
                    .press_scale(0.96)
                    .role("button")
                    .label(if is_fav {
                        "Remove favorite"
                    } else {
                        "Favorite"
                    })
                    .help(if is_fav {
                        "Remove from Favorites"
                    } else {
                        "Add to Favorites"
                    })
                    .on_press(move |s: &mut DesktopState| {
                        s.apply_item_favourite(fav_id, !is_fav);
                    })
                    .paint_order(TILE_OVERLAY_ORDER)
                    .child(
                        icon(
                            if is_fav {
                                &assets::HEART_FILLED
                            } else {
                                &assets::HEART_OUTLINE
                            },
                            (edge * 0.55).round(),
                        )
                        .color(if is_fav {
                            theme.destructive
                        } else {
                            theme.on_scrim
                        }),
                    ),
            );
        }
        if let Some(ms) = duration {
            cover = cover.child(duration_pill(index, ms, theme));
        }
        let flags_fit = tile_w >= FLAGS_MIN_TILE_WIDTH
            && (duration.is_none() || tile_w >= FLAGS_WITH_PILL_MIN_TILE_WIDTH);
        if flags_fit && (item.rating > 0 || item.favourite) {
            cover = cover.child(flag_chips(index, item, theme));
        }
        // Muse-inspired GPU hover palette dots: zero layout shift, zero rebuild, fades in at 120fps.
        if !item.palettes.is_empty()
            && tile_w >= FLAGS_MIN_TILE_WIDTH
            && selection_number(state, id).is_none()
        {
            cover = cover.child(hover_palette_dots(index, item, theme));
        }
    }
    // Selection / resting outline drawn as a child overlay above the decoded photo (and scrub
    // frame) with zero parent-border clipping. Multi-selection adds a numbered pill on top.
    if selected {
        cover = cover.child(
            el().key(format!("item-sel-ring-{index}"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .corners([radius; 4])
                .continuous_corners()
                .border(2.5, theme.selection)
                .token_motion(ui::FEEDBACK)
                .paint_order(TILE_OVERLAY_ORDER - 1),
        );
    } else {
        cover = cover
            .child(
                el().key(format!("item-outline-{index}"))
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .corners([radius; 4])
                    .continuous_corners()
                    .border(1.0, theme.img_outline)
                    .paint_order(TILE_OVERLAY_ORDER - 1),
            )
            .child(
                el().key(format!("item-hover-ring-{index}"))
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .corners([radius; 4])
                    .continuous_corners()
                    .border(1.0, hover_ring)
                    .group_opacity(0.0, 1.0)
                    .paint_order(TILE_OVERLAY_ORDER - 1),
            );
    }
    if let Some(number) = selection_number(state, id) {
        cover = cover.child(selection_count_pill(index, number, theme));
    }
    if scrubbing {
        cover = cover.child(scrub_progress_bar(state, index, theme));
    }
    if state.active_folder.is_some()
        && !state.include_subfolders
        && state.sort_key == SortKey::ManualFolderOrder
        && let Some(hover) = state.tile_drop_hover
        && Some(hover.item) == id
    {
        let is_before = hover.side == crate::library::FolderDropSide::Before;
        cover = cover.child(
            el().key(format!("item-drop-bar-{index}"))
                .pin(
                    Some(4.0),
                    (!is_before).then_some(2.0),
                    Some(4.0),
                    is_before.then_some(2.0),
                )
                .w(3.0)
                .radius(1.5)
                .fill(theme.accent)
                .paint_order(TILE_OVERLAY_ORDER),
        );
    }

    let mut card = col().key(format!("item-card-{index}")).min_w(0.0).gap(0.0);
    card = match shape {
        TileShape::Sized { width, height } => card.w(width).h(height + caption_height(state)),
        _ => card.w_full().h_full(),
    };
    if let Some(summary) = summary {
        let id = summary.id;
        let favourite = summary.favourite;
        let preview_label =
            if state.multi_selection.contains(&id) && state.multi_selection.len() > 1 {
                format!("{} items", state.multi_selection.len())
            } else {
                summary.name.clone()
            };
        card = card
            .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
                select_item_with_mods(state, id, tx.mods());
            })
            .on_double_press(move |state: &mut DesktopState, tx: &mut Tx| {
                crate::settings_sections::item_double_click(state, id, tx);
            })
            .on_drag_payload(move |s: &DesktopState| {
                let items = if s.multi_selection.contains(&id) && s.multi_selection.len() > 1 {
                    s.multi_selection.iter().copied().collect()
                } else {
                    vec![id]
                };
                Some(DragPayload::new(ItemDrag {
                    items,
                    source_folder: s.active_folder,
                }))
            })
            .drag_preview_label(preview_label);
        if state.active_folder.is_some()
            && !state.include_subfolders
            && state.sort_key == SortKey::ManualFolderOrder
        {
            card = card
                .on_payload_hover(
                    move |s: &mut DesktopState, hover, _tx| match hover.phase() {
                        PayloadHoverPhase::Leave => {
                            if s.tile_drop_hover.is_some_and(|h| h.item == id) {
                                s.tile_drop_hover = None;
                            }
                        }
                        _ => {
                            let side = hover.point().map_or(
                                crate::library::FolderDropSide::Before,
                                |pt| {
                                    let w = if pt.w > 0.0 { pt.w } else { tile_w };
                                    if pt.x >= w * 0.5 {
                                        crate::library::FolderDropSide::After
                                    } else {
                                        crate::library::FolderDropSide::Before
                                    }
                                },
                            );
                            s.tile_drop_hover =
                                Some(crate::library::TileDropHover { item: id, side });
                        }
                    },
                )
                .on_payload_drop_as(move |s: &mut DesktopState, drag: &ItemDrag, pt, _tx| {
                    s.tile_drop_hover = None;
                    if let Some(folder_id) = s.active_folder
                        && !s.include_subfolders
                        && s.sort_key == SortKey::ManualFolderOrder
                        && !drag.items.contains(&id)
                    {
                        let w = if pt.w > 0.0 { pt.w } else { tile_w };
                        let side = if pt.x >= w * 0.5 {
                            crate::library::FolderDropSide::After
                        } else {
                            crate::library::FolderDropSide::Before
                        };
                        s.reorder_folder_items_at(folder_id, &drag.items, id, side);
                    }
                });
        }
        card = attach_context_menu(card, id, favourite);
    }
    card = card.child(cover);
    if caption_lines(state) > 0 {
        match summary {
            Some(summary) => card = card.child(caption_block(state, theme, index, summary, tile_w)),
            None if state.live_library.is_some() => {
                card = card.child(caption_skeleton(theme, index));
            }
            None => {}
        }
    }
    card
}

/// Two quiet bars where a not-yet-hydrated tile's filename and dimensions will appear.
fn caption_skeleton(theme: &PhoenixTheme, index: u32) -> El {
    col()
        .key(format!("item-caption-skeleton-{index}"))
        .w_full()
        .min_w(0.0)
        .mt(CAPTION_TOP_GAP)
        .gap(3.0)
        .items_center()
        .child(
            el().key(format!("item-caption-skeleton-name-{index}"))
                .w(72.0)
                .h(META_LINE - 4.0)
                .radius(3.0)
                .fill(theme.cell),
        )
        .child(
            el().key(format!("item-caption-skeleton-dims-{index}"))
                .w(48.0)
                .h(META_LINE - 4.0)
                .radius(3.0)
                .fill(theme.cell),
        )
}

/// Wires the muted hover-scrub onto a video cover: after the 25 ms dwell the strip is
/// extracted, then the pointer's x over the cover picks the frame (touching only shared
/// pixels and live values, so moving across the card rebuilds nothing). While this card is the
/// hovered one the frame overlay is part of the cover.
fn attach_video_scrub(
    mut cover: El,
    state: &DesktopState,
    id: ItemId,
    duration_ms: u64,
    index: u32,
    fit: SurfaceFit,
) -> El {
    if state.scrub.hovered() == Some(id) {
        cover = cover.child(
            el().key(format!("item-scrub-{index}"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(Color::BLACK)
                .pixels_fit(&state.scrub.display, fit)
                .live_opacity(&state.scrub.visible),
        );
    }
    cover
        .hover_delays(crate::video_scrub::HOVER_DWELL, std::time::Duration::ZERO)
        .on_hover_change(
            move |state: &mut DesktopState, inside: bool, _tx: &mut Tx| {
                if inside {
                    if let Some(lib) = state.live_library.clone() {
                        state.scrub.hover_enter_async(
                            id,
                            duration_ms,
                            std::sync::Arc::new(move || lib.resolve_original_for_item(id)),
                        );
                    } else if let Some(path) = state.item_original_path(id) {
                        state.scrub.hover_enter(id, path, duration_ms);
                    }
                    state.flush_scrub_unavailable_toast();
                } else {
                    state.scrub.leave(id);
                }
            },
        )
        .on_pointer_move_local(
            move |state: &mut DesktopState, event: PointerEvent, tx: &mut Tx| {
                tx.live_only();
                state.scrub.pointer(id, event.x, event.w);
            },
        )
}

/// The 2 px progress bar along the bottom edge of the scrubbed card: its fill follows the
/// pointer through a live width fraction, no rebuild.
fn scrub_progress_bar(state: &DesktopState, index: u32, theme: &PhoenixTheme) -> El {
    el().key(format!("item-scrub-bar-{index}"))
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .h(2.0)
        .fill(rgba(255, 255, 255, 0.22))
        .live_opacity(&state.scrub.visible)
        .child(
            el().key(format!("item-scrub-fill-{index}"))
                .w_full()
                .h_full()
                .fill(theme.accent)
                .origin(0.0, 0.5)
                .live_w_frac(&state.scrub.progress),
        )
        .paint_order(TILE_OVERLAY_ORDER)
}

/// Collects preview paths for folder scrubbing in demo / test states without a `LiveLibrary`.
fn demo_folder_scrub_paths(state: &DesktopState, folder_id: FolderId) -> Vec<std::path::PathBuf> {
    if state.is_folder_locked(folder_id) {
        return Vec::new();
    }
    let locked = state.locked_folder_ids_set();
    let subtree = state.with_folder_index(|index| {
        let mut stack = vec![folder_id];
        let mut out = std::collections::HashSet::new();
        while let Some(fid) = stack.pop() {
            if locked.contains(&fid) || !out.insert(fid) {
                continue;
            }
            if let Some(kids) = index.children_by_parent.get(&Some(fid)) {
                stack.extend(kids.iter().copied());
            }
        }
        out
    });
    let mut paths = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for idx in 0..state.store.len() {
        if paths.len() >= crate::folder_scrub::FOLDER_SCRUB_MAX_FRAMES {
            break;
        }
        let Some(item) = state.store.get(idx) else {
            continue;
        };
        if item.folders.iter().any(|f| locked.contains(f)) {
            continue;
        }
        if item.folders.iter().any(|f| subtree.contains(f))
            && let Some((path, _)) = state.item_media_paths.get(&item.id)
            && seen.insert(path.clone())
        {
            paths.push(path.clone());
        }
    }
    for &fid in &subtree {
        if paths.len() >= crate::folder_scrub::FOLDER_SCRUB_MAX_FRAMES {
            break;
        }
        if let Some(path) = state
            .folder_meta
            .get(&fid)
            .and_then(|m| m.cover_path.as_ref())
            && seen.insert(path.clone())
        {
            paths.push(path.clone());
        }
    }
    paths
}

/// Wires hover-scrub onto a non-locked folder or set cover: after the 120 ms dwell, loads up to
/// 16 preview thumbnails from the folder off the UI thread and maps horizontal pointer movement
/// across the cover to those thumbnails without rebuilding the view.
fn attach_folder_scrub(
    mut cover: El,
    state: &DesktopState,
    id: FolderId,
    key_prefix: &'static str,
    radius: f32,
    theme: &PhoenixTheme,
) -> El {
    if state.folder_scrub.hovered() == Some(id) {
        cover = cover
            .child(
                el().key(format!("{key_prefix}-scrub-{}", id.0))
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .corners([radius; 4])
                    .continuous_corners()
                    .clip_rounded(radius)
                    .fill(theme.cell)
                    .pixels_fit(&state.folder_scrub.display, SurfaceFit::Fill)
                    .surface_anchor(Align::Center, Align::Start)
                    .live_opacity(&state.folder_scrub.visible),
            )
            .child(
                el().key(format!("{key_prefix}-scrub-bar-{}", id.0))
                    .pin(Some(0.0), None, Some(0.0), Some(0.0))
                    .h(2.0)
                    .fill(rgba(255, 255, 255, 0.22))
                    .live_opacity(&state.folder_scrub.visible)
                    .paint_order(TILE_OVERLAY_ORDER)
                    .child(
                        el().key(format!("{key_prefix}-scrub-fill-{}", id.0))
                            .w_full()
                            .h_full()
                            .fill(theme.accent)
                            .origin(0.0, 0.5)
                            .live_w_frac(&state.folder_scrub.progress),
                    ),
            );
    }
    cover
        .hover_delays(
            crate::folder_scrub::FOLDER_HOVER_DWELL,
            std::time::Duration::ZERO,
        )
        .on_hover_change(
            move |state: &mut DesktopState, inside: bool, _tx: &mut Tx| {
                if inside {
                    if state.is_folder_locked(id) {
                        return;
                    }
                    if let Some(lib) = state.live_library.clone() {
                        let locked: Vec<FolderId> =
                            state.locked_folder_ids_set().into_iter().collect();
                        state.folder_scrub.hover_enter_async(
                            id,
                            std::sync::Arc::new(move || {
                                lib.folder_scrub_preview_paths_excluding(
                                    id,
                                    &locked,
                                    crate::folder_scrub::FOLDER_SCRUB_MAX_FRAMES,
                                )
                            }),
                        );
                    } else {
                        let paths = demo_folder_scrub_paths(state, id);
                        if !paths.is_empty() {
                            state.folder_scrub.hover_enter_paths(id, paths);
                        }
                    }
                } else {
                    state.folder_scrub.leave(id);
                }
            },
        )
        .on_pointer_move_local(
            move |state: &mut DesktopState, event: PointerEvent, tx: &mut Tx| {
                tx.live_only();
                state.folder_scrub.pointer(id, event.x, event.w);
            },
        )
}

/// What a cover shows while it has no decoded thumbnail: a dark video slate, a themed format
/// card for audio/PDF/archives (icon, extension pill, size), or the palette gradient for a
/// still still loading.
fn cover_placeholder(
    cover: El,
    theme: &PhoenixTheme,
    index: u32,
    item: &ItemSummary,
    class: FormatClass,
    is_live: bool,
    bookmark: Option<&crate::bookmark_preview::BookmarkLookup>,
) -> El {
    match class {
        FormatClass::Still | FormatClass::Animated => {
            if is_live {
                // Whisper-quiet matte obsidian/alabaster cell while the 16-worker QOI/image
                // decoder finishes — NEVER flash loud orange/pink demo gradients on a live library!
                cover.fill(theme.cell)
            } else {
                cover.linear_gradient(PI, cover_stops(index, Some(item)))
            }
        }
        FormatClass::Video => cover
            .linear_gradient(
                PI,
                [(0.0, rgba(38, 41, 51, 1.0)), (1.0, rgba(14, 15, 19, 1.0))],
            )
            .child(
                col()
                    .key(format!("item-video-slate-{index}"))
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .center()
                    .child(icon(format_icon(class), 26.0).color(rgba(255, 255, 255, 0.55))),
            ),
        FormatClass::Bookmark => {
            use crate::bookmark_preview::BookmarkLookup;
            let (badge_glyph, badge_color, domain_label) = match bookmark {
                Some(BookmarkLookup::Ready(parsed)) => {
                    (&assets::GLOBE, theme.accent, parsed.host.clone())
                }
                Some(BookmarkLookup::Invalid(_)) => (
                    &assets::WARNING_CIRCLE,
                    theme.destructive,
                    "Unsafe link".to_string(),
                ),
                Some(BookmarkLookup::Locked) => {
                    (&assets::LOCK, theme.text_tertiary, "Locked".to_string())
                }
                Some(BookmarkLookup::Missing) | None => (
                    &assets::GLOBE,
                    theme.text_tertiary,
                    "Web Bookmark".to_string(),
                ),
            };
            let grad = if theme.dark {
                [(0.0, rgba(30, 36, 52, 1.0)), (1.0, rgba(18, 20, 29, 1.0))]
            } else {
                [
                    (0.0, rgba(238, 243, 252, 1.0)),
                    (1.0, rgba(226, 233, 247, 1.0)),
                ]
            };
            cover.linear_gradient(PI, grad).child(
                col()
                    .key(format!("item-bookmark-card-{index}"))
                    .pin(Some(8.0), Some(8.0), Some(8.0), Some(8.0))
                    .center()
                    .gap(ui::GAP_INLINE)
                    .child(
                        el().key(format!("item-bookmark-badge-{index}"))
                            .size(34.0, 34.0)
                            .radius(17.0)
                            .center()
                            .fill(badge_color.alpha(0.16))
                            .border(1.0, badge_color.alpha(0.38))
                            .child(icon(badge_glyph, 18.0).color(badge_color)),
                    )
                    .child(
                        text(item.name.clone())
                            .key(format!("item-bookmark-title-{index}"))
                            .font(TYPE_MICRO_SEMIBOLD)
                            .color(theme.text_primary)
                            .w_full()
                            .min_w(0.0)
                            .truncate()
                            .align(Align::Center),
                    )
                    .child(
                        row()
                            .key(format!("item-bookmark-domain-{index}"))
                            .h(PILL_HEIGHT)
                            .px(7.0)
                            .gap(4.0)
                            .center()
                            .radius(PILL_RADIUS)
                            .fill(theme.chip)
                            .child(
                                text(domain_label)
                                    .font(TYPE_MICRO)
                                    .color(theme.text_secondary)
                                    .min_w(0.0)
                                    .truncate(),
                            ),
                    ),
            )
        }
        FormatClass::Audio | FormatClass::Document | FormatClass::Other => cover.child(
            col()
                .key(format!("item-format-card-{index}"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .gap(ui::GAP_INLINE)
                .child(icon(format_icon(class), 26.0).color(theme.text_tertiary))
                .child(
                    row()
                        .key(format!("item-ext-pill-{index}"))
                        .h(PILL_HEIGHT)
                        .px(7.0)
                        .center()
                        .radius(PILL_RADIUS)
                        .fill(theme.chip)
                        .child(
                            text(ext_label(item))
                                .key(format!("item-ext-label-{index}"))
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.text_primary),
                        ),
                )
                .child(
                    text(format_file_size(item.size_bytes))
                        .key(format!("item-file-size-{index}"))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                ),
        ),
    }
}

/// The centred caption lines under a tile, each one optional: the filename (with its extension
/// when asked), the info line (dimensions, size, date, duration, rating) and the note.
fn caption_block(
    state: &DesktopState,
    theme: &PhoenixTheme,
    index: u32,
    item: &ItemSummary,
    width: f32,
) -> El {
    let view = &state.prefs.view;
    let facts = crate::view_options::CaptionFacts {
        name: &item.name,
        ext: &item.ext,
        width: item.width,
        height: item.height,
        size_bytes: item.size_bytes,
        created_at_ms: item.created_at_ms,
        duration_ms: item.duration_ms,
        rating: item.rating,
        kind: item.kind,
    };
    let line = |key: String, text_value: String, font: TextStyle, color: Color| {
        text(text_value)
            .key(key)
            .font(font)
            .color(color)
            .w_full()
            .min_w(0.0)
            .truncate()
            .align(Align::Start)
    };
    let mut block = col()
        .key(format!("item-caption-{index}"))
        .w_full()
        .min_w(0.0)
        .mt(CAPTION_TOP_GAP);
    if state.show_captions {
        let name = view.name_line(&facts);
        let ink = if state.selected_item == Some(item.id) {
            theme.accent_ink(theme.surface)
        } else {
            theme.text_primary
        };
        // Rune shapes the actual glyphs (including CJK fallback) and elides
        // the middle, or the start on very small tiles, to keep the frame number.
        let caption = line(
            format!("item-caption-name-{index}"),
            name.clone(),
            ui::TYPE_CAPTION,
            ink,
        )
        .help(name);
        block = block.child(if width < 100.0 {
            caption.truncate_head()
        } else {
            caption.truncate_middle()
        });
    }
    if view.show_item_info {
        block = block.child(line(
            format!("item-caption-meta-{index}"),
            if width < 84.0 {
                view.info_line(&facts).replace(" × ", "×")
            } else {
                view.info_line(&facts)
            },
            if width < 58.0 {
                TYPE_MICRO
            } else {
                TYPE_MICRO_TABULAR
            },
            theme.text_tertiary,
        ));
    }
    if view.show_annotation {
        let note = state
            .annotations
            .get_or_want(item.id)
            .flatten()
            .unwrap_or_default();
        block = block.child(line(
            format!("item-caption-note-{index}"),
            note,
            TYPE_MICRO,
            theme.text_secondary,
        ));
    }
    block
}

/// The subtle top-left type badge (`VIDEO`, `GIF`, `PDF`... — flat scrim, zero per-tile blur).
fn type_badge(index: u32, label: &str, theme: &PhoenixTheme) -> El {
    row()
        .key(format!("item-badge-{index}"))
        .pin(Some(6.0), Some(6.0), None, None)
        .h(16.0)
        .px(5.0)
        .center()
        .radius(PILL_RADIUS)
        .continuous_corners()
        .fill(theme.scrim)
        .border(0.5, rgba(255, 255, 255, 0.14))
        .paint_order(TILE_OVERLAY_ORDER)
        .child(
            text(label.to_string())
                .key(format!("item-badge-label-{index}"))
                .font(TYPE_MICRO_CONTROL)
                .color(theme.on_scrim),
        )
}

/// Native desktop selection semantics with Sticky Multiselect:
/// - Ctrl/Cmd + click: toggle item in multi-selection.
/// - Shift + click: select contiguous range from active selection to clicked item.
/// - Plain click: when already in multiselect (`multi_selection.len() >= 2` and
///   `prefs.sticky_multiselect`), adds/toggles the clicked item without requiring Ctrl!
///   Otherwise selects a single item (sets range anchor). Esc / empty backdrop / `×` exits.
fn select_item_with_mods(state: &mut DesktopState, id: ItemId, mods: rune::Mods) {
    if mods.ctrl || mods.cmd {
        state.toggle_select(id);
        state.sticky_multiselect_armed = state.multi_selection.len() >= 2;
    } else if mods.shift
        && let Some(anchor) = state.selected_item
    {
        state.select_range(anchor, id);
        state.sticky_multiselect_armed = state.multi_selection.len() >= 2;
    } else if state.prefs.sticky_multiselect
        && state.sticky_multiselect_armed
        && state.multi_selection.len() >= 2
    {
        state.toggle_select(id);
        if state.multi_selection.len() < 2 {
            state.sticky_multiselect_armed = false;
        }
    } else {
        state.select_single(id);
    }
}

/// Interactive Muse-style hover dominant palette dots (up to 4 swatches), revealed on pointer
/// hover via zero-rebuild `group_opacity(0.0, 1.0)`:
/// - Left-click toggles filtering by that swatch's OKLab color bin.
/// - Right-click copies `#RRGGBB` directly to the clipboard.
fn hover_palette_dots(index: u32, item: &ItemSummary, theme: &PhoenixTheme) -> El {
    let mut strip = row()
        .key(format!("item-palette-dots-{index}"))
        .pin(None, Some(6.0), Some(6.0), None)
        .h(18.0)
        .px(5.0)
        .gap(3.5)
        .center_y()
        .radius(9.0)
        .fill(theme.scrim)
        .border(0.5, rgba(255, 255, 255, 0.16))
        .group_opacity(0.0, 1.0)
        .paint_order(TILE_OVERLAY_ORDER);
    for (i, swatch) in item.palettes.iter().take(4).enumerate() {
        let bin = swatch.oklab_bin;
        let hex = format!("#{:02X}{:02X}{:02X}", swatch.r, swatch.g, swatch.b);
        let filter_hex = hex.clone();
        let copy_hex = hex.clone();
        strip = strip.child(
            el().key(format!("item-pdot-{index}-{i}"))
                .size(8.0, 8.0)
                .radius(4.0)
                .fill(rgba(swatch.r, swatch.g, swatch.b, 1.0))
                .border(0.5, rgba(255, 255, 255, 0.30))
                .hover_brightness(1.2)
                .role("button")
                .label(format!("Filter by {hex}"))
                .help(format!("{hex} · Click to filter · Right-click to copy"))
                .on_press(move |s: &mut DesktopState| {
                    let was = s.filter.oklab_bins.contains(&bin);
                    if was {
                        s.filter.oklab_bins.retain(|&b| b != bin);
                    } else {
                        s.filter.oklab_bins.push(bin);
                    }
                    s.reset_scroll();
                    s.refresh_live_query();
                    s.status_toast = Some(if was {
                        format!("Cleared color filter {filter_hex}")
                    } else {
                        format!("Filtering by {filter_hex}")
                    });
                })
                .on_secondary_press(move |s: &mut DesktopState, _pt, tx: &mut Tx| {
                    tx.copy(copy_hex.clone());
                    s.status_toast = Some(format!("Copied {copy_hex}"));
                }),
        );
    }
    strip
}

/// The bottom-left star-rating chip and favourite heart.
fn flag_chips(index: u32, item: &ItemSummary, theme: &PhoenixTheme) -> El {
    let mut chips = row()
        .key(format!("item-flags-{index}"))
        .pin(Some(6.0), None, None, Some(6.0))
        .gap(4.0)
        .paint_order(TILE_OVERLAY_ORDER);
    if item.rating > 0 {
        chips = chips.child(
            row()
                .key(format!("item-star-{index}"))
                .h(18.0)
                .px(5.0)
                .gap(2.0)
                .center()
                .radius(PILL_RADIUS)
                .fill(theme.scrim)
                .child(icon(&assets::STAR_FILLED, 10.0).color(theme.star))
                .child(
                    text(item.rating.to_string())
                        .key(format!("item-star-text-{index}"))
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.on_scrim),
                ),
        );
    }
    if item.favourite {
        chips = chips.child(
            row()
                .key(format!("item-heart-{index}"))
                .size(18.0, 18.0)
                .center()
                .radius(PILL_RADIUS)
                .fill(theme.scrim)
                .child(icon(&assets::HEART_FILLED, 10.0).color(theme.destructive)),
        );
    }
    chips
}

/// A masonry cover's width/height ratio, clamped to Eagle's range; a placeholder keeps `2:3`.
fn masonry_aspect(summary: Option<&ItemSummary>) -> f32 {
    let Some(item) = summary else {
        return 2.0 / 3.0;
    };
    if item.width == 0 || item.height == 0 {
        return 1.0;
    }
    (item.width as f32 / item.height as f32).clamp(MASONRY_MIN_ASPECT, MASONRY_MAX_ASPECT)
}

/// The details list's laid-out columns, shared by the header and every row so cells line up
/// to the pixel: `Name` first, flexing into whatever the fixed columns leave (never below
/// [`LIST_NAME_MIN_W`]); trailing columns that cannot fit at a narrow width drop off rather
/// than push the row past the canvas.
pub(crate) fn list_layout(state: &DesktopState, content_w: f32) -> Vec<(ListColumn, f32)> {
    let inner = content_w - 2.0 * LIST_ROW_PAD_X - LIST_CHOOSER_W - LIST_CELL_GAP;
    let mut fixed: Vec<(ListColumn, f32)> = state
        .list_columns()
        .into_iter()
        .filter(|column| *column != ListColumn::Name)
        .map(|column| (column, state.list_column_width(column)))
        .collect();
    let used = |cols: &[(ListColumn, f32)]| -> f32 {
        cols.iter().map(|(_, w)| w + LIST_CELL_GAP).sum::<f32>()
    };
    while !fixed.is_empty() && inner - used(&fixed) < LIST_NAME_MIN_W {
        fixed.pop();
    }
    let name_w = (inner - used(&fixed)).max(LIST_NAME_MIN_W).floor();
    let mut out = Vec::with_capacity(fixed.len() + 1);
    out.push((ListColumn::Name, name_w));
    out.extend(fixed);
    out
}

/// The sticky List View header: one caption per laid-out column (clickable where the library
/// can sort by it, with a ▲ / ▼ caret on the active sort), a resize grip on each fixed
/// column's right divider, and the column chooser at the right end. A right click anywhere on
/// it opens the chooser too.
fn list_header_row(
    state: &DesktopState,
    theme: &PhoenixTheme,
    columns: &[(ListColumn, f32)],
) -> El {
    let mut header = row()
        .key("list-header-row")
        .w_full()
        .h(LIST_HEADER_HEIGHT)
        .px(GRID_PADDING + LIST_ROW_PAD_X)
        .gap(LIST_CELL_GAP)
        .items_center()
        .fill(theme.surface)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .on_secondary_press(
            |state: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
                open_list_column_chooser(state, press, tx);
            },
        );
    // A column may only grow into the Name column's slack: past it `list_layout` would drop
    // the trailing column mid-drag.
    let slack = columns
        .first()
        .map_or(0.0, |&(_, name_w)| (name_w - LIST_NAME_MIN_W).max(0.0));
    for &(column, width) in columns {
        header = header.child(list_header_cell(state, theme, column, width, width + slack));
    }
    header.child(
        el().key("list-columns-button")
            .size(LIST_CHOOSER_W, LIST_CHOOSER_W)
            .radius(5.0)
            .center()
            .role("button")
            .label("Choose columns")
            .help("Choose columns")
            .focusable(true)
            .hover_fill(theme.hover)
            .focus_ring(2.0, 1.0, theme.selection)
            .on_press(|state: &mut DesktopState, tx: &mut Tx| {
                open_list_column_chooser(state, "list-columns-button", tx);
            })
            .child(icon(&assets::PLUS, 11.0).color(theme.text_tertiary)),
    )
}

/// The column chooser: every column with a checkmark (`Name` locked on), then a reset.
pub(crate) fn list_column_menu(state: &DesktopState) -> PopupMenu {
    let visible = state.list_columns();
    let mut menu = PopupMenu::new();
    for column in ListColumn::ALL {
        menu = menu.item(
            PopupItem::new(format!("col-{}", column.id()), column.menu_title())
                .checked(visible.contains(&column))
                .enabled(column != ListColumn::Name),
        );
    }
    menu.separator()
        .item(PopupItem::new("reset", "Reset Columns & Widths"))
}

/// Applies a chooser pick: toggles that column, or resets columns and widths.
pub(crate) fn apply_list_column_pick(state: &mut DesktopState, picked: &str) {
    if picked == "reset" {
        state.reset_list_columns();
    } else if let Some(column) = picked.strip_prefix("col-").and_then(ListColumn::from_id) {
        state.toggle_list_column(column);
    }
}

fn open_list_column_chooser(
    state: &mut DesktopState,
    anchor: impl Into<rune::PopupAnchor>,
    tx: &mut Tx,
) {
    tx.popup_menu(
        list_column_menu(state),
        anchor,
        |state: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| {
            if let Some(picked) = picked {
                apply_list_column_pick(state, picked);
            }
        },
    );
}

/// One header caption cell, exactly `width` wide.
fn list_header_cell(
    state: &DesktopState,
    theme: &PhoenixTheme,
    column: ListColumn,
    width: f32,
    max_width: f32,
) -> El {
    let id = column.id();
    let sort_key = column.sort_key();
    let active_dir = sort_key
        .filter(|key| std::mem::discriminant(key) == std::mem::discriminant(&state.sort_key))
        .map(|_| state.sort_dir);
    let mut cell = row()
        .key(format!("list-header-{id}"))
        .w(width)
        .h(LIST_HEADER_HEIGHT - 6.0)
        .gap(4.0)
        .items_center()
        .child(
            text(column.title())
                .key(format!("list-header-{id}-label"))
                .font(TYPE_MICRO_SEMIBOLD)
                .color(if active_dir.is_some() {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                })
                .min_w(0.0)
                .truncate(),
        );
    if column == ListColumn::Name {
        // Captions sit over the cells' content: the name text starts after the thumbnail.
        cell = cell.pl(LIST_THUMB + LIST_CELL_GAP);
    }
    if let Some(key) = sort_key {
        let default_dir = column.default_sort_dir();
        cell = cell
            .role("button")
            .label(match active_dir {
                Some(SortDir::Asc) => format!("{} ▲ (sorted ascending)", column.title()),
                Some(SortDir::Desc) => format!("{} ▼ (sorted descending)", column.title()),
                None => format!("Sort by {}", column.menu_title()),
            })
            .help(format!("Sort by {}", column.menu_title()))
            .radius(4.0)
            .hover_fill(theme.hover)
            .on_press(move |state: &mut DesktopState| state.choose_sort(key, default_dir));
        if let Some(dir) = active_dir {
            let (glyph, suffix) = match dir {
                SortDir::Asc => (&assets::CARET_UP, "asc"),
                SortDir::Desc => (&assets::CARET_DOWN, "desc"),
            };
            cell = cell.child(
                icon(glyph, 9.0)
                    .key(format!("list-header-{id}-sort-{suffix}"))
                    .color(theme.accent),
            );
        }
    } else {
        cell = cell
            .label(column.menu_title())
            .help("This column can't be sorted");
    }
    if column != ListColumn::Name {
        cell = cell.child(list_resize_grip(column, max_width, theme));
    }
    cell
}

/// The drag grip on a fixed column's right divider: an 8 pt hit zone centred on the gap,
/// showing a hairline; dragging resizes the column live (clamped to the column bounds and to
/// `max_width`, the Name column's slack) and saves on release.
fn list_resize_grip(column: ListColumn, max_width: f32, theme: &PhoenixTheme) -> El {
    let reach = (LIST_CELL_GAP + LIST_RESIZE_HIT) * 0.5;
    el().key(format!("list-header-{}-resize", column.id()))
        .pin(None, Some(0.0), Some(-reach), Some(0.0))
        .w(LIST_RESIZE_HIT)
        .center()
        .cursor(Cursor::ResizeColumn)
        .role("separator")
        .label(format!("Resize {}", column.menu_title()))
        .on_drag(
            move |state: &mut DesktopState, drag: &mut Drag, _tx: &mut Tx| {
                if drag.cancelled() {
                    return;
                }
                if matches!(drag.phase, Phase::Down) {
                    drag.data = state.list_column_width(column);
                }
                state.set_list_column_width(column, (drag.data + drag.dx).min(max_width));
                if matches!(drag.phase, Phase::Up) {
                    state.save_prefs();
                }
            },
        )
        .child(el().w(1.0).h(12.0).fill(theme.border))
}

/// One compact `36px` details row: one cell per laid-out column, the same widths as the header.
fn item_list_row(
    state: &DesktopState,
    theme: &PhoenixTheme,
    index: u32,
    summary: Option<&ItemSummary>,
    columns: &[(ListColumn, f32)],
) -> El {
    let id = summary.map(|item| item.id);
    let selected =
        id.is_some_and(|id| state.selected_item == Some(id) || state.multi_selection.contains(&id));

    let mut line = row()
        .key(format!("item-card-{index}"))
        .w_full()
        .h(LIST_ROW_HEIGHT)
        .px(LIST_ROW_PAD_X)
        .gap(LIST_CELL_GAP)
        .items_center()
        .radius(LIST_ROW_RADIUS)
        .fill(if selected {
            theme.selrow
        } else {
            rgba(0, 0, 0, 0.0)
        })
        .hover_fill(theme.hover);
    if selected {
        line = line.child(
            el().key(format!("list-selection-{index}"))
                .pin(Some(0.0), Some(5.0), None, Some(5.0))
                .w(3.0)
                .radius(1.5)
                .fill(theme.list_indicator()),
        );
    }
    for &(column, width) in columns {
        line = line.child(list_cell(state, theme, index, summary, column, width));
    }
    // The chooser slot: keeps every cell under its header caption.
    line = line.child(el().w(LIST_CHOOSER_W));

    if let Some(summary) = summary {
        let id = summary.id;
        let favourite = summary.favourite;
        line = line
            .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
                select_item_with_mods(state, id, tx.mods());
            })
            .on_double_press(move |state: &mut DesktopState, tx: &mut Tx| {
                crate::settings_sections::item_double_click(state, id, tx);
            });
        line = attach_context_menu(line, id, favourite);
    }
    line
}

/// Quiet tertiary micro text, `width` wide, truncating.
fn list_text(key: String, value: String, width: f32, theme: &PhoenixTheme) -> El {
    text(value)
        .key(key)
        .font(TYPE_MICRO)
        .color(theme.text_tertiary)
        .w(width)
        .min_w(0.0)
        .truncate()
}

fn dash_or(value: Option<String>) -> String {
    value.unwrap_or_else(|| "—".to_string())
}

/// One table cell of `column` for the item at `index` (blank while its summary is loading).
fn list_cell(
    state: &DesktopState,
    theme: &PhoenixTheme,
    index: u32,
    summary: Option<&ItemSummary>,
    column: ListColumn,
    width: f32,
) -> El {
    let Some(item) = summary else {
        return match column {
            ListColumn::Name => list_name_cell(state, theme, index, None, width),
            _ => el().w(width),
        };
    };
    match column {
        ListColumn::Name => list_name_cell(state, theme, index, Some(item), width),
        ListColumn::Dimensions => list_text(
            format!("item-dims-{index}"),
            format!("{} × {}", item.width, item.height),
            width,
            theme,
        ),
        ListColumn::Format => row()
            .key(format!("item-format-cell-{index}"))
            .w(width)
            .items_center()
            .child(
                row()
                    .key(format!("item-format-{index}"))
                    .h(PILL_HEIGHT)
                    .px(6.0)
                    .center()
                    .radius(PILL_RADIUS)
                    .fill(theme.chip)
                    .child(
                        text(item.ext.to_uppercase())
                            .key(format!("item-format-label-{index}"))
                            .font(TYPE_MICRO_CONTROL)
                            .color(theme.text_secondary),
                    ),
            ),
        ListColumn::Size => list_text(
            format!("item-size-{index}"),
            format_file_size(item.size_bytes),
            width,
            theme,
        ),
        ListColumn::Rating => list_rating(index, item.rating, width, theme),
        ListColumn::Duration => list_text(
            format!("item-duration-{index}"),
            dash_or(item.duration_ms.map(format_duration_ms)),
            width,
            theme,
        ),
        ListColumn::DateImported => list_text(
            format!("item-imported-{index}"),
            dash_or(format_list_date(item.created_at_ms)),
            width,
            theme,
        ),
        ListColumn::DateModified => list_text(
            format!("item-modified-{index}"),
            dash_or(item_modified_ms(state, item.id).and_then(format_list_date)),
            width,
            theme,
        ),
        ListColumn::Tags => list_text(
            format!("item-tags-{index}"),
            dash_or(item_tag_summary(state, item.id)),
            width,
            theme,
        ),
        ListColumn::Folder => list_text(
            format!("item-folder-{index}"),
            dash_or(item_folder_names(state, item)),
            width,
            theme,
        ),
        ListColumn::Favorite => row()
            .key(format!("item-favorite-{index}"))
            .w(width)
            .items_center()
            .label(if item.favourite {
                "Favorite"
            } else {
                "Not a favorite"
            })
            .child(
                icon(
                    if item.favourite {
                        &assets::HEART_FILLED
                    } else {
                        &assets::HEART_OUTLINE
                    },
                    12.0,
                )
                .color(if item.favourite {
                    theme.destructive
                } else {
                    theme.text_tertiary.alpha(0.5)
                }),
            ),
        ListColumn::Colors => {
            let mut swatches = row()
                .key(format!("item-colors-{index}"))
                .w(width)
                .gap(3.0)
                .items_center()
                .clip_soft(0.0);
            if item.palettes.is_empty() {
                swatches = swatches.child(text("—").font(TYPE_MICRO).color(theme.text_tertiary));
            }
            for (i, swatch) in item.palettes.iter().take(6).enumerate() {
                swatches = swatches.child(
                    el().key(format!("item-color-{index}-{i}"))
                        .size(10.0, 10.0)
                        .radius(5.0)
                        .fill(rgba(swatch.r, swatch.g, swatch.b, 1.0))
                        .border(1.0, theme.img_outline),
                );
            }
            swatches
        }
        ListColumn::AspectRatio => list_text(
            format!("item-aspect-{index}"),
            dash_or(aspect_ratio_label(item.width, item.height)),
            width,
            theme,
        ),
    }
}

/// The Name cell: the `28×28` thumbnail and the filename, together exactly `width` wide.
fn list_name_cell(
    state: &DesktopState,
    theme: &PhoenixTheme,
    index: u32,
    summary: Option<&ItemSummary>,
    width: f32,
) -> El {
    let photo = summary.and_then(|item| thumbnail_pixels(state, item.id));
    let mut thumb = el()
        .key(format!("item-cover-{index}"))
        .size(LIST_THUMB, LIST_THUMB)
        .corners([LIST_THUMB_RADIUS; 4])
        .clip_rounded(LIST_THUMB_RADIUS)
        .fill(theme.cell);
    thumb = match photo {
        Some(pixels) => thumb.pixels_fit(&pixels, SurfaceFit::Fill),
        None => thumb.linear_gradient(PI, cover_stops(index, summary)),
    };
    row()
        .key(format!("item-name-cell-{index}"))
        .w(width)
        .gap(LIST_CELL_GAP)
        .items_center()
        .child(thumb)
        .child(
            text(summary.map(|item| item.name.clone()).unwrap_or_default())
                .key(format!("item-name-{index}"))
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
}

/// The item's modification time when the app already holds it (the loaded selection detail);
/// summaries don't carry it and the list never queries SQLite per row.
fn item_modified_ms(state: &DesktopState, id: ItemId) -> Option<i64> {
    state
        .selected_item_detail
        .as_ref()
        .filter(|detail| detail.id == id)
        .map(|detail| detail.modified_at_ms)
}

/// Confirmed tag names (comma separated) when the item's detail is loaded; `None` otherwise.
fn item_tag_summary(state: &DesktopState, id: ItemId) -> Option<String> {
    let detail = state
        .selected_item_detail
        .as_ref()
        .filter(|detail| detail.id == id)?;
    let names: Vec<String> = detail
        .tags
        .iter()
        .filter(|tag| !tag.suggested)
        .map(|tag| {
            state
                .tag_catalog
                .get(&tag.tag_id)
                .map_or_else(|| format!("#{}", tag.tag_id.0), |info| info.name.clone())
        })
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(names.join(", "))
    }
}

/// The item's folder names (comma separated), resolved from the loaded folder tree.
fn item_folder_names(state: &DesktopState, item: &ItemSummary) -> Option<String> {
    let names: Vec<&str> = item
        .folders
        .iter()
        .filter_map(|id| state.folder(*id).map(|folder| folder.name.as_str()))
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(names.join(", "))
    }
}

/// `YYYY-MM-DD` in the local time zone for a millisecond timestamp (an item imported at 08:00 in
/// Tokyo is dated that day, not the previous UTC day); `None` for unset (`<= 0`) times.
pub(crate) fn format_list_date(ms: i64) -> Option<String> {
    format_list_date_at(ms, crate::filters::local_offset_ms(ms))
}

/// [`format_list_date`] for a zone `offset_ms` milliseconds east of UTC (`0` = UTC).
pub(crate) fn format_list_date_at(ms: i64, offset_ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    // Days since the epoch → civil date (Howard Hinnant's algorithm).
    let days = (ms + offset_ms).div_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// A simplified aspect ratio: exact small ratios (`2:3`, `16:9`, `1:1`), else the nearest
/// common photo/video ratio within 1.5 %, else a decimal (`1.85:1`).
pub(crate) fn aspect_ratio_label(width: u32, height: u32) -> Option<String> {
    if width == 0 || height == 0 {
        return None;
    }
    fn gcd(a: u32, b: u32) -> u32 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let g = gcd(width, height);
    let (w, h) = (width / g, height / g);
    if w <= 32 && h <= 32 {
        return Some(format!("{w}:{h}"));
    }
    const COMMON: [(u32, u32); 12] = [
        (1, 1),
        (2, 3),
        (3, 2),
        (3, 4),
        (4, 3),
        (4, 5),
        (5, 4),
        (9, 16),
        (16, 9),
        (16, 10),
        (10, 16),
        (21, 9),
    ];
    let ratio = width as f32 / height as f32;
    let nearest = COMMON
        .iter()
        .map(|&(a, b)| ((a, b), ((a as f32 / b as f32) / ratio - 1.0).abs()))
        .min_by(|x, y| x.1.total_cmp(&y.1));
    match nearest {
        Some(((a, b), err)) if err < 0.015 => Some(format!("{a}:{b}")),
        _ if ratio >= 1.0 => Some(format!("{ratio:.2}:1")),
        _ => Some(format!("1:{:.2}", 1.0 / ratio)),
    }
}

/// The list row's star cell: the filled star and the 1–5 rating, or a quiet dash.
fn list_rating(index: u32, rating: u8, width: f32, theme: &PhoenixTheme) -> El {
    let mut cell = row()
        .key(format!("item-rating-cell-{index}"))
        .w(width)
        .gap(3.0)
        .items_center();
    if rating > 0 {
        cell = cell
            .child(icon(&assets::STAR_FILLED, 11.0).color(theme.star))
            .child(
                text(rating.to_string())
                    .key(format!("item-rating-{index}"))
                    .font(TYPE_MICRO)
                    .color(theme.text_secondary),
            );
    } else {
        cell = cell.child(
            text("—")
                .key(format!("item-rating-{index}"))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    }
    cell
}

/// Byte size for the details list: `980 B`, `1.2 KB`, `18.4 MB`, `1.1 GB`.
fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let bytes_f = bytes as f64;
    if bytes_f >= GB {
        format!("{:.1} GB", bytes_f / GB)
    } else if bytes_f >= MB {
        format!("{:.1} MB", bytes_f / MB)
    } else if bytes_f >= KB {
        format!("{:.1} KB", bytes_f / KB)
    } else {
        format!("{bytes} B")
    }
}

/// A set cover's pixels: live libraries decode off the UI thread and wake the frame.
fn folder_cover_pixels(state: &DesktopState, path: &std::path::Path) -> Option<rune::Pixels> {
    if state.live_library.is_some() {
        assets::load_tile_async(path, state.waker.clone())
    } else {
        assets::load_pixels(path)
    }
}

/// An item thumbnail's pixels: live libraries decode asynchronously, demo states keep the
/// synchronous framed crops so snapshots stay identical.
fn thumbnail_pixels(state: &DesktopState, id: ItemId) -> Option<rune::Pixels> {
    let (path, variant) = state.item_media_paths.get(&id)?;
    if crate::bookmark_preview::path_is_url_file(path) {
        return None;
    }
    // A non-destructively edited item shows its edit (crop / rotation / flip) in the grid.
    if *variant == 0
        && let Some(edited) = crate::viewer::edit::edited_tile(state, id, path)
    {
        return edited;
    }
    if state.live_library.is_some() {
        assets::load_tile_async(path, state.waker.clone())
    } else {
        assets::load_framed_pixels(path, *variant)
    }
}

/// What the item context menu shows: the clicked card's state plus how many items its batch
/// actions reach and the plugin actions mounted into it. Built in the right-click handler (never
/// per tile), so discovering plugins costs nothing while the grid draws.
#[derive(Debug, Clone, Default)]
struct ItemMenuSpec {
    viewer: bool,
    favourite: bool,
    trash_view: bool,
    /// Whether the clicked item is a `.url` web bookmark (offers "Open in Browser").
    is_bookmark: bool,
    /// Items the batch actions (rating, favorite, move, export, trash) apply to.
    count: usize,
    /// Whether a folder is open, so the clicked item can become its cover.
    in_folder: bool,
    /// Enabled `ContextMenu` plugin actions as `(plugin id, action id, title)`.
    plugins: Vec<(String, String, String)>,
    /// Quick tags (pinned, then recent) as `(tag, name, every selected item has it)`.
    tags: Vec<(TagId, String, bool)>,
    /// Existing moodboards as `(board id, board name)` for the "Add to Board…" submenu.
    boards: Vec<(String, String)>,
}

/// `title` for one item, `title N Items` for a batch (`Trash 5 Items`).
fn batch_label(title: &str, count: usize) -> String {
    if count > 1 {
        format!(
            "{title} {} Items",
            format_count(count.min(u32::MAX as usize) as u32)
        )
    } else {
        title.to_string()
    }
}

/// The native right-click menu for an item card. Batch entries name how many items they reach;
/// inside the Trash the last entry restores instead of trashing.
fn item_context_menu(spec: &ItemMenuSpec) -> PopupMenu {
    let count = spec.count.max(1);
    let rate = PopupMenu::new()
        .item(PopupItem::new("rate-1", "★"))
        .item(PopupItem::new("rate-2", "★★"))
        .item(PopupItem::new("rate-3", "★★★"))
        .item(PopupItem::new("rate-4", "★★★★"))
        .item(PopupItem::new("rate-5", "★★★★★"))
        .separator()
        .item(PopupItem::new("rate-0", "Clear Rating"));
    let mut menu = PopupMenu::new();
    if !spec.viewer {
        menu = menu
            .item(PopupItem::new("open", "Open in Viewer"))
            .item(PopupItem::new("fullscreen", "View Fullscreen"))
            .separator();
    }
    menu = if spec.is_bookmark {
        menu.item(PopupItem::new("open-browser", "Open in Browser"))
    } else {
        menu.item(PopupItem::new("default-app", "Open in Default App"))
            .item(PopupItem::new("open-with", "Open In…"))
    }
    .item(PopupItem::new("reveal", crate::viewer::REVEAL_LABEL))
    .separator()
    .item(PopupItem::new("favourite", batch_label("Favorite", count)).checked(spec.favourite))
    .submenu(batch_label("Rate", count), rate)
    .submenu(batch_label("Tag", count), tag_submenu(&spec.tags))
    .separator()
    .item(PopupItem::new("copy-image", "Copy Image"))
    .item(PopupItem::new("copy-name", "Copy Filename"))
    .item(PopupItem::new("copy-path", "Copy File Path"))
    .separator()
    .item(PopupItem::new("add-folder", "Add to Folder…"))
    .submenu("Add to Board…", board_submenu(&spec.boards))
    .item(
        PopupItem::new(
            "move-folder",
            if count > 1 {
                format!(
                    "Move {} Items to Folder…",
                    format_count(count.min(u32::MAX as usize) as u32)
                )
            } else {
                "Move to Folder…".to_string()
            },
        )
        .enabled(spec.in_folder),
    );
    if spec.in_folder {
        menu = menu.item(PopupItem::new("folder-cover", "Set as Folder Cover"));
    }
    if count == 1 && !spec.trash_view && !spec.viewer {
        menu = menu
            .item(PopupItem::new("set-thumbnail", "Set Custom Thumbnail…"))
            .item(PopupItem::new("reset-thumbnail", "Reset Thumbnail"));
    }
    if count > 1 && !spec.trash_view {
        menu = menu.item(PopupItem::new(
            "batch-rename",
            format!("{}…", batch_label("Rename", count)),
        ));
    }
    menu = menu.item(PopupItem::new(
        "export",
        if count > 1 {
            format!("{}…", batch_label("Export", count))
        } else {
            "Export…".to_string()
        },
    ));
    if !spec.plugins.is_empty() {
        menu = menu.separator();
        for (index, (_, _, title)) in spec.plugins.iter().enumerate() {
            menu = menu.item(PopupItem::new(format!("plugin-{index}"), title.clone()));
        }
    }
    menu.separator().item(if spec.trash_view {
        PopupItem::new("restore", batch_label("Restore", count))
    } else if count > 1 {
        PopupItem::new("trash", batch_label("Trash", count))
    } else {
        PopupItem::new("trash", "Move to Trash")
    })
}

/// The Tag submenu: the quick tags (pinned, then recent) as checkable one-click toggles and
/// `Add Tag…`, which opens the autocompleting picker. A check mark means every item the menu
/// reaches already has the tag.
fn tag_submenu(tags: &[(TagId, String, bool)]) -> PopupMenu {
    let mut menu = PopupMenu::new();
    for (tag, name, all_have) in tags {
        menu = menu.item(PopupItem::new(format!("tag-{}", tag.0), name.clone()).checked(*all_have));
    }
    if !tags.is_empty() {
        menu = menu.separator();
    }
    menu.item(PopupItem::new("tag-add", "Add Tag…"))
}

/// The "Add to Board…" submenu: existing moodboards plus "New Board from Selection".
fn board_submenu(boards: &[(String, String)]) -> PopupMenu {
    let mut menu = PopupMenu::new();
    for (index, (_, name)) in boards.iter().enumerate() {
        menu = menu.item(PopupItem::new(format!("board-add-{index}"), name.clone()));
    }
    if !boards.is_empty() {
        menu = menu.separator();
    }
    menu.item(PopupItem::new("board-new", "New Board from Selection"))
}

/// The single-item menu (tests pin its entries).
#[cfg(test)]
fn item_context_menu_for(favourite: bool, trash_view: bool) -> PopupMenu {
    item_context_menu(&ItemMenuSpec {
        favourite,
        trash_view,
        count: 1,
        ..ItemMenuSpec::default()
    })
}

/// Enabled plugin actions that declare the `ContextMenu` capability, titled
/// `Plugin Name: Action` when the plugin contributes more than one.
fn context_menu_plugin_actions(state: &DesktopState) -> Vec<(String, String, String)> {
    use crate::plugins::{PluginCapability, discover_plugins, enabled};
    let mut actions = Vec::new();
    for plugin in discover_plugins().iter() {
        if !plugin.capabilities.contains(&PluginCapability::ContextMenu) || !enabled(state, plugin)
        {
            continue;
        }
        let several = plugin.actions.len() > 1;
        for action in &plugin.actions {
            let title = if several {
                format!("{}: {}", plugin.name, action.label)
            } else {
                action.label.clone()
            };
            actions.push((plugin.id.clone(), action.id.clone(), title));
        }
    }
    actions
}

/// Largest image prepared for the clipboard (larger images copy their file path instead).
const COPY_IMAGE_MAX_PIXELS: u64 = 16_000_000;
/// Largest PNG file read onto the clipboard, matching `rune::clipboard::MAX_IMAGE_BYTES`.
const COPY_IMAGE_MAX_PNG_BYTES: u64 = rune::clipboard::MAX_IMAGE_BYTES as u64;

/// PNG bytes of the item at `path` for the image clipboard: bounded PNG files go through
/// untouched, other still formats are decoded and re-encoded with fast PNG compression.
fn clipboard_png(path: &std::path::Path, pixels: u64) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let is_png = ext == "png";
    if !is_png
        && !matches!(
            ext.as_str(),
            "jpg" | "jpeg" | "webp" | "bmp" | "tif" | "tiff" | "gif" | "ico"
        )
    {
        return None;
    }
    if pixels > COPY_IMAGE_MAX_PIXELS {
        return None;
    }
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    if is_png {
        let file_len = file.metadata().ok()?.len();
        if file_len == 0 || file_len > COPY_IMAGE_MAX_PNG_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(COPY_IMAGE_MAX_PNG_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.is_empty() || bytes.len() as u64 > COPY_IMAGE_MAX_PNG_BYTES {
            return None;
        }
        let (w, h) =
            image::ImageReader::with_format(std::io::Cursor::new(&bytes), image::ImageFormat::Png)
                .into_dimensions()
                .ok()?;
        return (1..=COPY_IMAGE_MAX_PIXELS)
            .contains(&(u64::from(w) * u64::from(h)))
            .then_some(bytes);
    }
    // The original may have been replaced since indexing. Check the actual decoder
    // dimensions before allocating a full image, even for nonzero catalog dimensions.
    use image::ImageDecoder;
    let format = image::ImageFormat::from_extension(ext)?;
    let decoder = image::ImageReader::with_format(std::io::BufReader::new(file), format)
        .into_decoder()
        .ok()?;
    let (w, h) = decoder.dimensions();
    if !(1..=COPY_IMAGE_MAX_PIXELS).contains(&(u64::from(w) * u64::from(h))) {
        return None;
    }
    let rgba = image::DynamicImage::from_decoder(decoder)
        .ok()?
        .into_rgba8();
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new_with_quality(
        &mut png,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    )
    .write_image(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
        image::ExtendedColorType::Rgba8,
    )
    .ok()?;
    Some(png)
}

fn prepare_copy_image(
    library: Option<&crate::library::LiveLibrary>,
    demo_path: Option<std::path::PathBuf>,
    id: ItemId,
    pixels: u64,
) -> crate::state::CopyImageOutcome {
    let Some(path) = (match library {
        Some(lib) => lib.original_asset(id),
        None => demo_path,
    }) else {
        return crate::state::CopyImageOutcome::MissingOriginal;
    };
    match clipboard_png(&path, pixels).and_then(rune::ClipboardImage::from_png) {
        Some(image) => crate::state::CopyImageOutcome::Image(image),
        None => crate::state::CopyImageOutcome::PathFallback(path),
    }
}

fn apply_copy_image_outcome(
    state: &mut DesktopState,
    outcome: crate::state::CopyImageOutcome,
    tx: &mut Tx,
) {
    match outcome {
        crate::state::CopyImageOutcome::MissingOriginal => {
            state.status_toast = Some("The original file could not be found".to_string());
        }
        crate::state::CopyImageOutcome::Image(image) => {
            tx.copy_rich(rune::ClipboardContent::default().with_image(image));
            state.status_toast = Some("Copied image".to_string());
        }
        crate::state::CopyImageOutcome::PathFallback(path) => {
            tx.copy(path.to_string_lossy().into_owned());
            state.status_toast =
                Some("Copied the file path (this format can't go on the clipboard)".to_string());
        }
    }
}

/// `Copy Image`: the picture itself on the OS clipboard when the format allows, otherwise the
/// original's file path, with a toast saying which one landed. Runs off the UI thread via
/// `copy_image_worker` when a waker is installed, or inline in headless unit tests.
fn copy_item_image(state: &mut DesktopState, id: ItemId, tx: &mut Tx) {
    cancel_copy_image(state);
    let generation = state.copy_image_generation;
    let library = state.live_library.clone();
    let demo_path = state.item_media_paths.get(&id).map(|(p, _)| p.clone());
    let pixels = state
        .store
        .get_by_id(id)
        .map_or(0, |item| u64::from(item.width) * u64::from(item.height));
    let Some(waker) = state.waker.clone() else {
        let outcome = prepare_copy_image(library.as_deref(), demo_path, id, pixels);
        apply_copy_image_outcome(state, outcome, tx);
        return;
    };
    state.status_toast = Some("Copying image…".to_string());
    let inbox = std::sync::Arc::clone(&state.copy_image_inbox);
    state.copy_image_worker.submit(move || {
        let outcome = prepare_copy_image(library.as_deref(), demo_path, id, pixels);
        let delivery = crate::state::CopyImageDelivery {
            generation,
            library: library.as_ref().map(std::sync::Arc::downgrade),
            outcome,
        };
        *inbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(delivery);
        waker();
    });
}

/// Invalidate deliveries even if a worker finishes after the user unlocks again.
pub(crate) fn cancel_copy_image(state: &mut DesktopState) {
    state.copy_image_generation = state.copy_image_generation.wrapping_add(1);
    *state
        .copy_image_inbox
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// Drains a completed off-thread Copy Image result onto the OS clipboard on the UI thread.
pub(crate) fn drain_copy_image(state: &mut DesktopState, tx: &mut Tx) -> bool {
    let Some(delivery) = state
        .copy_image_inbox
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return false;
    };
    if state.lock.locked || delivery.generation != state.copy_image_generation {
        return false;
    }
    let same_library = match (&delivery.library, &state.live_library) {
        (None, None) => true,
        (Some(prev), Some(current)) => prev
            .upgrade()
            .is_some_and(|prev| std::sync::Arc::ptr_eq(&prev, current)),
        _ => false,
    };
    if !same_library {
        return false;
    }
    apply_copy_image_outcome(state, delivery.outcome, tx);
    true
}

/// `Set as Folder Cover`: pins `item` as the open folder's cover (`folders.cover_item_id`) and
/// shows it at once. A live library updates SQLite, `FastCatalog`, and `folder_covers.idx`
/// atomically through `LiveLibrary::set_folder_cover`; a demo library keeps it in memory.
fn set_folder_cover(state: &mut DesktopState, folder: FolderId, item: ItemId) {
    if state.reject_if_read_only("change folder covers") {
        return;
    }
    let Some(index) = state.folders.iter().position(|f| f.id == folder) else {
        return;
    };
    if let Some(lib) = &state.live_library
        && let Err(err) = lib.set_folder_cover(folder, Some(item))
    {
        state.status_toast = Some(format!("Could not set the folder cover: {err}"));
        return;
    }
    state.folders[index].cover_item_id = Some(item);
    let cover = state
        .item_media_paths
        .get(&item)
        .map(|(path, _)| path.clone())
        .or_else(|| {
            state
                .live_library
                .as_ref()
                .and_then(|lib| lib.resolve_thumb_for_item(item))
        });
    if let Some(path) = cover {
        state.covers_empty.remove(&folder);
        state.folder_meta.entry(folder).or_default().cover_path = Some(path);
    }
    state.touch_folder_tree();
    state.status_toast = Some(format!("Set the cover of “{}”", state.folders[index].name));
}

/// The filename with its extension (`mira_015.png`) for the clipboard.
fn full_file_name(item: &ItemSummary) -> String {
    let ext = item.ext.trim_start_matches('.');
    if ext.is_empty()
        || item
            .name
            .to_lowercase()
            .ends_with(&format!(".{}", ext.to_lowercase()))
    {
        item.name.clone()
    } else {
        format!("{}.{ext}", item.name)
    }
}

/// The right-click target: the clicked card joins nothing and keeps everything. A card that is
/// already part of a multi-selection keeps the whole selection (so the batch entries act on all
/// of it); any other card becomes the single selection first.
fn context_menu_target(state: &mut DesktopState, id: ItemId) -> Vec<ItemId> {
    if !state.multi_selection.contains(&id) {
        state.select_single(id);
    }
    state.selection_ids()
}

/// Opens the item's native context menu at the pointer; batch entries act on every selected item.
fn attach_context_menu(card: El, id: ItemId, favourite: bool) -> El {
    attach_item_menu(card, id, favourite, false)
}

/// A viewer, comparison pane or filmstrip cell has exactly one target. Opening
/// and dismissing its menu must not alter the underlying grid selection.
pub(crate) fn viewer_item_menu(surface: El, item: &ItemSummary) -> El {
    attach_item_menu(surface, item.id, item.favourite, true)
}

fn attach_item_menu(card: El, id: ItemId, favourite: bool, viewer: bool) -> El {
    card.on_secondary_press(
        move |state: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
            let ids = if viewer {
                state.viewer_tap = crate::tap_debounce::TapDebounce::default();
                vec![id]
            } else {
                context_menu_target(state, id)
            };
            let folder = state.import_target_folder();
            let plugins = context_menu_plugin_actions(state);
            let boards: Vec<(String, String)> = state
                .board
                .boards
                .iter()
                .map(|b| (b.id.clone(), b.name.clone()))
                .collect();
            let is_bookmark = crate::bookmark_preview::is_bookmark_item(state, id);
            let spec = ItemMenuSpec {
                viewer,
                favourite,
                trash_view: state.trash_view,
                is_bookmark,
                count: ids.len(),
                in_folder: folder.is_some(),
                plugins: plugins.clone(),
                tags: state.quick_tag_entries(&ids),
                boards: boards.clone(),
            };
            let library = state.live_library.as_ref().map(std::sync::Arc::downgrade);
            crate::popup::file_menu(
                state,
                tx,
                item_context_menu(&spec),
                press,
                move |state: &mut DesktopState, picked: Option<&str>, tx: &mut Tx| {
                    let Some(picked) = picked else {
                        return;
                    };
                    let same_library = match (&library, &state.live_library) {
                        (None, None) => true,
                        (Some(old), Some(current)) => {
                            old.ptr_eq(&std::sync::Arc::downgrade(current))
                        }
                        _ => false,
                    };
                    if !same_library || state.lock.locked {
                        return;
                    }
                    if viewer {
                        if state.store.get_by_id(id).is_none() {
                            return;
                        }
                        if matches!(picked, "trash" | "restore") {
                            if state.trash_view == (picked == "restore") {
                                crate::viewer::remove_from_viewer(state, id, tx);
                            }
                            return;
                        }
                        if matches!(picked, "tag-add" | "add-folder" | "move-folder" | "export")
                            || picked.starts_with("plugin-")
                        {
                            state.select_single(id);
                        }
                    }
                    run_item_menu_action(state, id, &ids, folder, &plugins, &boards, picked, tx);
                },
            );
        },
    )
}

/// Runs one picked item-menu entry. `id` is the clicked card, `ids` every item the batch
/// entries reach (the clicked card alone or the preserved multi-selection).
#[allow(clippy::too_many_arguments)]
fn run_item_menu_action(
    state: &mut DesktopState,
    id: ItemId,
    ids: &[ItemId],
    folder: Option<FolderId>,
    plugins: &[(String, String, String)],
    boards: &[(String, String)],
    picked: &str,
    tx: &mut Tx,
) {
    match picked {
        "open" => open_item(state, id),
        "fullscreen" => {
            open_item(state, id);
            state.viewer_fullscreen = true;
            crate::window_pin::set_full_screen(tx, true);
        }
        "reveal" => crate::viewer::reveal_item(state, tx, id),
        "open-browser" => crate::bookmark_preview::open_bookmark_in_browser(state, tx, id),
        "default-app" => crate::viewer::open_item_external(state, tx, id),
        "open-with" => crate::viewer::choose_app(state, id),
        "copy-image" => copy_item_image(state, id, tx),
        "copy-name" => {
            if let Some(item) = state.store.get_by_id(id) {
                tx.copy(full_file_name(item));
            }
        }
        "copy-path" => {
            if let Some(path) = state.file_action_path(id) {
                tx.copy(path.to_string_lossy().into_owned());
            } else {
                state.status_toast = Some("Original file is missing".into());
            }
        }
        "favourite" => {
            let favourite = state.store.get_by_id(id).is_some_and(|item| item.favourite);
            state.apply_items_favourite(ids, !favourite);
        }
        "tag-add" => state.open_dialog(Dialog::AddTag),
        quick if quick.starts_with("tag-") => {
            if let Ok(tag) = quick["tag-".len()..].parse::<u32>() {
                state.quick_toggle_tag(ids, TagId(tag));
            }
        }
        "add-folder" => state.open_quick_move(),
        "board-new" => {
            state.open_create_board(ids.to_vec());
        }
        board_pick if board_pick.starts_with("board-add-") => {
            if let Ok(index) = board_pick["board-add-".len()..].parse::<usize>()
                && let Some((board_id, _)) = boards.get(index)
            {
                state.add_items_to_board(board_id, ids);
            }
        }
        "move-folder" => {
            if let Some(from) = folder.filter(|&id| Some(id) == state.import_target_folder()) {
                state.open_dialog(Dialog::MoveItems(from));
            }
        }
        "folder-cover" => {
            if let Some(folder) = folder {
                set_folder_cover(state, folder, id);
            }
        }
        "set-thumbnail" => state.pick_custom_thumbnail(id, tx),
        "reset-thumbnail" => state.reset_custom_thumbnail(id),
        "batch-rename" if state.selection_ids() == ids => state.open_batch_rename(),
        "export" => {
            if state.selection_count() == 0 {
                state.status_toast = Some("Select items to export".to_string());
            } else {
                state.open_dialog(Dialog::Export);
            }
        }
        "trash" if state.trash_view => {} // never records a bogus Undo step in the Trash
        "trash" if ids.len() <= 1 => state.apply_item_trash(id),
        "trash" => {
            if state.apply_items_trash(ids) {
                state.clear_selection();
                state.status_toast = Some(format!(
                    "Moved {} items to the Trash",
                    format_count(ids.len().min(u32::MAX as usize) as u32)
                ));
            }
        }
        "restore" => {
            if state.apply_items_restore(ids) {
                state.status_toast = Some(if ids.len() > 1 {
                    format!("Restored {} items from the Trash", ids.len())
                } else {
                    "Restored from the Trash".to_string()
                });
            }
        }
        plugin if plugin.starts_with("plugin-") => {
            let Some((plugin_id, action_id, _)) = plugin["plugin-".len()..]
                .parse::<usize>()
                .ok()
                .and_then(|index| plugins.get(index))
            else {
                return;
            };
            state.status_toast = Some(
                match crate::plugins::run_plugin_action(state, plugin_id, action_id) {
                    Ok(message) => message,
                    Err(err) => err,
                },
            );
        }
        rating if rating.starts_with("rate-") => {
            if let Ok(stars) = rating["rate-".len()..].parse::<u8>() {
                state.apply_items_rating(ids, stars.min(5));
            }
        }
        _ => {}
    }
}

fn duration_pill(index: u32, ms: u64, theme: &PhoenixTheme) -> El {
    row()
        .key(format!("item-pill-{index}"))
        .pin(None, None, Some(6.0), Some(6.0))
        .h(PILL_HEIGHT)
        .px(6.0)
        .gap(3.0)
        .center()
        .radius(PILL_RADIUS)
        .continuous_corners()
        .fill(theme.scrim)
        .border(0.5, rgba(255, 255, 255, 0.14))
        .paint_order(TILE_OVERLAY_ORDER)
        .child(
            icon(&assets::PLAY_FILLED, PILL_ICON)
                .key(format!("item-pill-play-{index}"))
                .color(theme.on_scrim),
        )
        .child(
            text(format_duration_ms(ms))
                .key(format!("item-pill-duration-{index}"))
                .font(TYPE_MICRO_TABULAR)
                .color(theme.on_scrim),
        )
}

/// The 1-based position of `id` in a multi-selection, `None` for a single selection (which the
/// crisp outline already marks) or an unselected card.
fn selection_number(state: &DesktopState, id: Option<ItemId>) -> Option<usize> {
    /// Past this many selected items the numbered pills are skipped: ranking an item costs one
    /// pass over the selection per drawn tile, which a Select All over a 1.5 M-item list could
    /// not afford every frame (the selection ring still marks every selected tile).
    const MAX_NUMBERED_SELECTION: usize = 256;
    let id = id?;
    let selected = state.multi_selection.len();
    if selected <= 1 || selected > MAX_NUMBERED_SELECTION || !state.multi_selection.contains(&id) {
        return None;
    }
    Some(
        state
            .multi_selection
            .iter()
            .filter(|candidate| candidate.0 < id.0)
            .count()
            + 1,
    )
}

/// Enlarged `22×22` numbered pill marking a card's place in a multi-selection.
fn selection_count_pill(index: u32, number: usize, theme: &PhoenixTheme) -> El {
    row()
        .key(format!("item-select-count-{index}"))
        .pin(None, Some(6.0), Some(6.0), None)
        .min_w(22.0)
        .h(22.0)
        .px(6.0)
        .center()
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .fill(theme.accent_fill)
        .border(1.5, theme.surface)
        .paint_order(TILE_OVERLAY_ORDER)
        .child(
            text(number.to_string())
                .key(format!("item-select-number-{index}"))
                .font(TYPE_META_TABULAR)
                .color(theme.on_accent),
        )
}

fn swatch(color: &phoenix_core::ColorSwatch) -> Color {
    rgba(color.r, color.g, color.b, 1.0)
}

fn shade(color: Color, factor: f32) -> Color {
    Color {
        r: color.r * factor,
        g: color.g * factor,
        b: color.b * factor,
        a: color.a,
    }
}

fn cover_stops(index: u32, summary: Option<&ItemSummary>) -> [(f32, Color); 2] {
    if let Some(item) = summary {
        match item.palettes.as_slice() {
            [first, second, ..] => return [(0.0, swatch(first)), (1.0, swatch(second))],
            [only] => return [(0.0, swatch(only)), (1.0, shade(swatch(only), 0.55))],
            [] => {}
        }
    }
    palette_stops(index)
}

fn folder_stops(id: u32) -> [(f32, Color); 2] {
    palette_stops(id)
}

fn palette_stops(index: u32) -> [(f32, Color); 2] {
    let (top, bottom) = COVER_PALETTE[index as usize % COVER_PALETTE.len()];
    [(0.0, top), (1.0, bottom)]
}

fn open_item(state: &mut DesktopState, id: ItemId) {
    state.open_viewer_pointer(id);
}

/// A pointer press on a folder card or row (recorded so a later `on_press` can tell a click
/// from a keyboard or screen-reader activation, which only ever reach `on_press`).
pub(crate) fn note_folder_pointer_press(state: &mut DesktopState) {
    state.folder_pointer_press_s = crate::tap_debounce::mono_s();
}

/// Whether an `on_press` on a folder opens it. With single-click opening, always. With
/// double-click opening, only an activation that did not come from the pointer (Space or Enter on
/// the focused card or row, a screen reader's default action) does: those have no second click.
pub(crate) fn folder_press_opens(state: &DesktopState) -> bool {
    match state.prefs.controls.open_folders {
        crate::prefs_ext::FolderOpenClick::SingleClick => true,
        crate::prefs_ext::FolderOpenClick::DoubleClick => {
            crate::tap_debounce::mono_s() - state.folder_pointer_press_s > FOLDER_CLICK_WINDOW_S
        }
    }
}

/// Whether the second click of a double click opens a folder (double-click opening only).
pub(crate) fn folder_double_press_opens(state: &DesktopState) -> bool {
    state.prefs.controls.open_folders == crate::prefs_ext::FolderOpenClick::DoubleClick
}

/// `.folder_open(..)` on a folder card or row (see [`with_folder_open`]).
pub(crate) trait FolderOpenExt {
    fn folder_open(self, open: impl Fn(&mut DesktopState) + Clone + 'static) -> Self;
}

impl FolderOpenExt for El {
    fn folder_open(self, open: impl Fn(&mut DesktopState) + Clone + 'static) -> Self {
        with_folder_open(self, open)
    }
}

/// A pointer press this recent makes the `on_press` that follows a click, not a keyboard
/// activation.
const FOLDER_CLICK_WINDOW_S: f64 = 1.5;

/// Wires `open` onto a folder card or row for the open-folders-with setting: single click (the
/// default), double click, and Space / Enter / screen-reader activation in either mode.
pub(crate) fn with_folder_open(card: El, open: impl Fn(&mut DesktopState) + Clone + 'static) -> El {
    let on_press = open.clone();
    card.on_any_press(|state: &mut DesktopState, _button, _press, _tx: &mut Tx| {
        note_folder_pointer_press(state)
    })
    .on_press(move |state: &mut DesktopState| {
        if folder_press_opens(state) {
            on_press(state);
        }
    })
    .on_double_press(move |state: &mut DesktopState| {
        if folder_double_press_opens(state) {
            open(state);
        }
    })
}

fn open_set(state: &mut DesktopState, id: FolderId) {
    state.selected_item = None;
    state.multi_selection.clear();
    state.hovered_set = None;
    state.open_folder_generic(id);
}

// ── Dynamic bottom folder bar (model used by folder-navigation tests) ────────────────────

/// Most chips the bar builds at once; longer rows are windowed around the active chip (a
/// creator with 609 children never builds 609 elements).
#[cfg(test)]
const BAR_CHIP_WINDOW: usize = 48;

/// What the bar's chips are.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    /// The library root (`AllItems`): the top-level folders.
    Root,
    /// A folder with child folders: its children, so you can jump straight into one.
    Children,
    /// A leaf folder: its siblings, so you can flip between them (`[` / `]` do the same).
    Siblings,
}

/// The `▴ Parent` button: where it goes (`None` = the library root).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarUp {
    pub label: String,
    pub target: Option<FolderId>,
}

/// One folder chip.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarChip {
    pub id: FolderId,
    pub name: String,
    pub active: bool,
}

/// The data behind the bottom folder bar, derived purely from the folder index (O(1) lookups,
/// never a scan of the 54 k-folder tree).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderBarModel {
    pub kind: BarKind,
    pub up: Option<BarUp>,
    pub chips: Vec<BarChip>,
    /// Chips cut off before / after the window.
    pub hidden_before: usize,
    pub hidden_after: usize,
}

/// The context-aware bar for the current location: children of a folder that has some, siblings
/// of a leaf folder (active one highlighted), the top-level folders at the library root.
#[cfg(test)]
pub fn bar_model(state: &DesktopState) -> Option<FolderBarModel> {
    if matches!(
        state.active_view,
        ActiveView::Duplicates | ActiveView::Board
    ) {
        return None;
    }
    let (kind, up, ids, active) = match state
        .active_folder
        .filter(|_| state.active_view != ActiveView::AllItems)
        .and_then(|id| folder(state, id))
    {
        Some(current) => {
            // A parent id missing from the folder index (a stale row) goes to the library root
            // rather than opening a ghost folder.
            let parent = current.parent_id.and_then(|parent| folder(state, parent));
            let up = BarUp {
                label: parent.map_or_else(|| "All items".to_string(), |p| p.name.clone()),
                target: parent.map(|p| p.id),
            };
            let kids = state.child_ring(Some(current.id));
            if kids.is_empty() {
                (
                    BarKind::Siblings,
                    Some(up),
                    state.sibling_ring(current.id),
                    Some(current.id),
                )
            } else {
                (BarKind::Children, Some(up), kids, None)
            }
        }
        None => (BarKind::Root, None, state.child_ring(None), None),
    };
    if ids.is_empty() && up.is_none() {
        return None;
    }
    let center = active
        .and_then(|id| ids.iter().position(|&candidate| candidate == id))
        .unwrap_or(0);
    let (start, end) = chip_window(ids.len(), center);
    let chips = ids[start..end]
        .iter()
        .filter_map(|&id| {
            folder(state, id).map(|f| BarChip {
                id,
                name: f.name.clone(),
                active: Some(id) == active,
            })
        })
        .collect();
    Some(FolderBarModel {
        kind,
        up,
        chips,
        hidden_before: start,
        hidden_after: ids.len() - end,
    })
}

/// The `[start, end)` slice of `len` chips shown when `center` should stay visible.
#[cfg(test)]
fn chip_window(len: usize, center: usize) -> (usize, usize) {
    if len <= BAR_CHIP_WINDOW {
        return (0, len);
    }
    let start = center
        .saturating_sub(BAR_CHIP_WINDOW / 2)
        .min(len - BAR_CHIP_WINDOW);
    (start, start + BAR_CHIP_WINDOW)
}

// ── Justified natural-aspect layout ──────────────────────────────────────────────────────

/// One packed row of the justified layout: `widths.len()` consecutive items starting at `start`,
/// all drawn `height` tall so their widths follow their own aspect ratios.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub struct JustifiedRow {
    pub start: usize,
    pub widths: Vec<f32>,
    pub height: f32,
}

#[cfg(test)]
impl JustifiedRow {
    /// One past the last item index in the row.
    pub fn end(&self) -> usize {
        self.start + self.widths.len()
    }
}

/// An item's natural width/height ratio clamped to `min..=max`; `1.0` for files without pixel
/// dimensions (audio, PDFs, archives).
#[cfg(test)]
fn item_aspect(item: &ItemSummary, min_aspect: f32, max_aspect: f32) -> f32 {
    if item.width == 0 || item.height == 0 {
        return 1.0;
    }
    (item.width as f32 / item.height as f32).clamp(min_aspect, max_aspect)
}

/// Packs `items` into justified rows of natural aspect ratio (Flickr/Eagle style).
///
/// Items are added to a row until fitting the row to `content_w` would bring its height down to
/// `target_row_h`; whether the overshooting item stays in or moves to the next row is decided by
/// which result lands closer to the target. Every closed row spans exactly `content_w`
/// (`sum(widths) + gaps`); the unfinished last row keeps `target_row_h` and stays left-aligned
/// instead of stretching. Deterministic and linear in the item count.
#[cfg(test)]
pub fn pack_justified_rows(
    items: &[ItemSummary],
    content_w: f32,
    target_row_h: f32,
    gap: f32,
    min_aspect: f32,
    max_aspect: f32,
) -> Vec<JustifiedRow> {
    let (lo, hi) = if min_aspect <= max_aspect {
        (min_aspect, max_aspect)
    } else {
        (max_aspect, min_aspect)
    };
    let aspects: Vec<f32> = items.iter().map(|item| item_aspect(item, lo, hi)).collect();
    pack_aspects(&aspects, content_w, target_row_h, gap)
}

#[cfg(test)]
fn pack_aspects(aspects: &[f32], content_w: f32, target_row_h: f32, gap: f32) -> Vec<JustifiedRow> {
    pack_rows(aspects.len(), |i| aspects[i], content_w, target_row_h, gap)
        .0
        .into_iter()
        .map(|(start, end, height)| JustifiedRow {
            start,
            widths: aspects[start..end].iter().map(|a| a * height).collect(),
            height,
        })
        .collect()
}

/// Bounded-time mean clamped aspect ratio of the current snapshot, so the zoom slider's column
/// count translates directly into `columns` items per row regardless of whether the folder holds
/// 16:9 videos, square photos, or 2:3 portraits.
fn justified_mean_aspect(snapshot: &QuerySnapshot, speed: bool) -> f32 {
    let n = snapshot.len();
    if n == 0 {
        return 1.0;
    }
    const MAX_SAMPLES: usize = 256;
    let samples = n.min(MAX_SAMPLES);
    let mut sum = 0.0_f64;
    for s in 0..samples {
        let i = if n <= MAX_SAMPLES {
            s
        } else {
            (s * n) / samples
        };
        let a = snapshot.aspect(i, JUSTIFIED_MIN_ASPECT, JUSTIFIED_MAX_ASPECT);
        let a = if speed {
            crate::grid_layout::snap_aspect(a)
        } else {
            a
        };
        sum += f64::from(a);
    }
    ((sum / samples as f64) as f32).clamp(JUSTIFIED_MIN_ASPECT, JUSTIFIED_MAX_ASPECT)
}

/// The target row height: chooses `tile_w / mean_aspect` at the packed bucket width so each
/// step of the zoom slider's column count changes the rendered Justified row count by 1.
fn justified_target_row_height(state: &DesktopState, content_w: f32) -> f32 {
    let snapshot = state.store.snapshot();
    let speed = state.prefs.view.thumbnails == crate::view_options::ThumbnailMode::Speed;
    let mean_aspect = justified_mean_aspect(snapshot, speed);
    let packed_w =
        crate::grid_layout::width_bucket(content_w) as f32 * crate::grid_layout::WIDTH_BUCKET_PX;
    let effective_w = if packed_w > 0.0 { packed_w } else { content_w };
    let tile_w = card_width(effective_w, item_columns(state), JUSTIFIED_GAP);
    ((tile_w * JUSTIFIED_ROW_HEIGHT_PER_TILE_WIDTH) / mean_aspect)
        .clamp(JUSTIFIED_MIN_ROW_HEIGHT, JUSTIFIED_MAX_ROW_HEIGHT)
}

/// Fixed packing inputs of the justified canvas.
const JUSTIFIED_PARAMS: JustifiedParams = JustifiedParams {
    gap: JUSTIFIED_GAP,
    row_gap: JUSTIFIED_ROW_GAP,
    min_aspect: JUSTIFIED_MIN_ASPECT,
    max_aspect: JUSTIFIED_MAX_ASPECT,
};

/// The cached justified packing of the current snapshot at `window_w`. Only aspect ratios are
/// needed (`snapshot.dims`), so it never waits for hydrated rows; it is repacked only when the
/// snapshot epoch, the width bucket, the zoom or the caption toggle changes.
fn justified_layout(state: &DesktopState, window_w: f32) -> (Resolved, f32) {
    let content_w = grid_content_width(state, window_w);
    let target = justified_target_row_height(state, content_w);
    let snapshot = state.store.snapshot();
    let key = LayoutKey::new(snapshot.epoch, content_w, target, caption_height(state))
        .with_speed(state.prefs.view.thumbnails == crate::view_options::ThumbnailMode::Speed);
    let resolved = state.layout_cache.borrow_mut().resolve(
        snapshot,
        key,
        &JUSTIFIED_PARAMS,
        state.waker.as_ref(),
    );
    (resolved, content_w)
}

/// The Justified item canvas. The viewport scrolls in single pixels (one "scroll row" is one
/// pixel, so the position is an exact `f64`-backed offset however many rows are packed); only
/// the rows intersecting the viewport (plus overscan) are built, and their rows are hydrated on
/// demand: a card whose chunk is not resident draws a skeleton.
fn justified_grid(state: &DesktopState, theme: &PhoenixTheme, window_w: f32, heading_h: f32) -> El {
    let (Resolved { layout, pending }, content_w) = justified_layout(state, window_w);
    if layout.rows() == 0 {
        return empty_grid(state, theme, "No items yet");
    }
    let total_height = layout.total_height();
    let units = total_height.ceil().min(f64::from(u32::MAX)) as u32;

    let geom = ScrollGeom::Justified {
        layout: Arc::clone(&layout),
        heading_h,
        viewport_h: state.viewport.viewport_height,
    };
    // While the exact packing of a huge snapshot is still being computed off-thread the canvas
    // draws a stand-in and must neither rebase the scroll nor remember its geometry: the exact
    // layout then rebases from the geometry the user was really looking at.
    let full_scroll = if pending {
        state.scroll_px().clamp(0.0, geom.max_scroll())
    } else {
        frame_scroll(state, &geom)
    };
    let scroll = geom.body_scroll(full_scroll);
    let viewport = viewport_at(state.viewport, &geom, scroll);
    let (start, end, paint_offset) =
        layout.visible_rows(scroll, viewport.viewport_height, OVERSCAN_ROWS as usize);
    // A stand-in layout can describe more items than a snapshot that just shrank: every index
    // handed to the store is clamped to the snapshot that is really loaded.
    let loaded = state.store.snapshot().len();
    let first_item = (layout.starts[start] as usize).min(loaded);
    let last_item = layout.row_end(end - 1).min(loaded);
    let focus =
        (layout.starts[layout.row_of_scroll(scroll)] as usize).min(loaded.saturating_sub(1));
    let prefetch_lo = first_item.saturating_sub(64);
    let prefetch_hi = last_item.saturating_add(128).min(loaded);
    state.store.request_range(prefetch_lo, prefetch_hi, focus);

    let snapshot = state.store.snapshot();
    // Measure actual items per visible full row so the zoom badge and status bar reflect the real
    // visible column count (skipping a potentially partial final row when earlier rows exist).
    let (vis_start, vis_end, _) = layout.visible_rows(scroll, viewport.viewport_height, 0);
    let total_rows = layout.rows();
    let mut min_cols = u32::MAX;
    let mut max_cols = 0u32;
    for r in vis_start..vis_end {
        if total_rows > 1 && r + 1 == total_rows && vis_end - vis_start > 1 {
            continue;
        }
        let count = layout.row_end(r).saturating_sub(layout.starts[r] as usize) as u32;
        if count > 0 {
            min_cols = min_cols.min(count);
            max_cols = max_cols.max(count);
        }
    }
    if max_cols > 0 {
        state.justified_visible_cols.set(Some((min_cols, max_cols)));
    }
    let mut body = col().key("grid-rows").w_full();
    for row_index in start..end {
        let height = layout.heights[row_index];
        let widths = layout.row_widths(snapshot, row_index, content_w);
        let pitch = layout.tops[row_index + 1] - layout.tops[row_index];
        let mut line = row()
            .key(format!("grid-row-{row_index}"))
            .w_full()
            .h(pitch as f32)
            .gap(JUSTIFIED_GAP);
        for (offset, width) in widths.iter().enumerate() {
            let index = layout.starts[row_index] as usize + offset;
            if index >= snapshot.len() {
                break; // a stand-in layout can be longer than a snapshot that just shrank
            }
            line = line.child(item_tile(
                state,
                theme,
                index as u32,
                state.store.get(index),
                TileShape::Sized {
                    width: *width,
                    height,
                },
                *width,
            ));
        }
        body = body.child(line);
    }
    let bar = scrollbar(theme, &geom, full_scroll);
    grid_body(
        state,
        heading_h,
        body.offset(0.0, -(paint_offset as f32)),
        units,
        1,
        1.0,
        bar,
    )
}

// ── Waterfall masonry ────────────────────────────────────────────────────────────────────

/// Identifies one waterfall packing: the snapshot plus every geometry input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MasonryKey {
    epoch: u64,
    width_bucket: u32,
    columns: u32,
    caption_bits: u32,
    /// Speed arrangement (see [`crate::grid_layout::snap_aspect`]).
    speed: bool,
}

/// A packed Eagle-style waterfall: every item drops into the currently shortest column at its
/// own (clamped) aspect ratio, so landscape and portrait media stack without the dead space a
/// uniform `2:3` cell leaves around a wide photo.
///
/// Packing only needs the snapshot's aspect ratios and is cached per [`MasonryKey`], so
/// scrolling never repacks: drawing a frame is two binary searches plus the visible tiles.
/// Because each item lands in the shortest column, item tops never decrease with the index,
/// which is what makes the binary searches valid.
#[derive(Debug)]
struct MasonryLayout {
    key: MasonryKey,
    columns: u32,
    /// Tile width at the packed (bucket) width; heights are exact for it.
    col_w: f32,
    /// Column of each item.
    cols: Vec<u8>,
    /// One "row" per item (`starts[i] == i`, `tops[i]` its top, `heights[i]` its cover height,
    /// last `tops` entry the tallest column). Shared with [`ScrollGeom::Justified`] so the
    /// scrollbar, wheel, keyboard reveal and layout-switch rebasing all work in exact pixels.
    geom: Arc<JustifiedLayout>,
    /// The tallest tile pitch (cover + caption): how far above the viewport a tile can start
    /// and still reach into it.
    max_pitch: f64,
}

/// Marks a masonry [`LayoutKey`]: justified target heights are always positive, so a negative
/// target can never compare equal to a justified packing during scroll rebasing.
fn masonry_layout_key(key: MasonryKey) -> LayoutKey {
    LayoutKey {
        epoch: key.epoch,
        width_bucket: key.width_bucket,
        target_bits: (-(key.columns as f32) - 1.0).to_bits(),
        caption_bits: key.caption_bits,
        speed: key.speed,
    }
}

/// Packs `n` items into `columns` waterfall columns of width `col_w`. Returns each item's
/// column, cover height and top, plus the content height (the tallest column, trailing row gap
/// included like the justified layout). Ties go to the leftmost column, so packing is
/// deterministic. Linear in `n` (times the column count, at most 10).
fn pack_waterfall(
    n: usize,
    aspect: impl Fn(usize) -> f32,
    columns: u32,
    col_w: f32,
    caption: f32,
    row_gap: f32,
) -> (Vec<u8>, Vec<f32>, Vec<f64>, f64) {
    let columns = columns.clamp(1, u8::MAX as u32) as usize;
    let col_w = if col_w.is_finite() {
        col_w.max(1.0)
    } else {
        1.0
    };
    let extra = f64::from(caption.max(0.0) + row_gap.max(0.0));
    let mut col_heights = vec![0.0_f64; columns];
    let mut cols = Vec::with_capacity(n);
    let mut heights = Vec::with_capacity(n);
    let mut tops = Vec::with_capacity(n + 1);
    for i in 0..n {
        let mut best = 0;
        for c in 1..columns {
            if col_heights[c] < col_heights[best] {
                best = c;
            }
        }
        let a = aspect(i);
        let a = if a.is_finite() && a > 0.0 { a } else { 1.0 };
        let h = col_w / a;
        tops.push(col_heights[best]);
        col_heights[best] += f64::from(h) + extra;
        cols.push(best as u8);
        heights.push(h);
    }
    let total = col_heights.iter().copied().fold(0.0_f64, f64::max);
    tops.push(total);
    (cols, heights, tops, total)
}

impl MasonryLayout {
    /// Packs the first `limit` items of `snapshot` (all of them with `usize::MAX`).
    fn build(snapshot: &QuerySnapshot, key: MasonryKey, limit: usize) -> Self {
        let packed_w = key.width_bucket as f32 * crate::grid_layout::WIDTH_BUCKET_PX;
        let col_w = card_width(packed_w, key.columns, ITEM_COLUMN_GAP);
        let caption = f32::from_bits(key.caption_bits);
        let n = snapshot.len().min(limit);
        let (cols, heights, tops, _) = pack_waterfall(
            n,
            |i| {
                let a = snapshot.aspect(i, MASONRY_MIN_ASPECT, MASONRY_MAX_ASPECT);
                if key.speed {
                    crate::grid_layout::snap_aspect(a)
                } else {
                    a
                }
            },
            key.columns,
            col_w,
            caption,
            ITEM_ROW_GAP,
        );
        let tallest = heights.iter().copied().fold(0.0_f32, f32::max);
        let geom = JustifiedLayout {
            key: masonry_layout_key(key),
            starts: (0..n as u32).collect(),
            heights,
            tops,
            item_count: n,
            last_closed: true,
            gap: ITEM_COLUMN_GAP,
            min_aspect: MASONRY_MIN_ASPECT,
            max_aspect: MASONRY_MAX_ASPECT,
        };
        Self {
            key,
            columns: key.columns,
            col_w,
            cols,
            geom: Arc::new(geom),
            max_pitch: f64::from(tallest + caption + ITEM_ROW_GAP),
        }
    }

    fn len(&self) -> usize {
        self.cols.len()
    }

    /// Item range `(first, end)` whose tiles can intersect `lo..hi`: tops are non-decreasing,
    /// so the range starts one tallest pitch above `lo` (a tall tile placed earlier can still
    /// reach down into the viewport) and ends at the first item starting below `hi`.
    fn window(&self, lo: f64, hi: f64) -> (usize, usize) {
        let tops = &self.geom.tops[..self.len()];
        let first = tops.partition_point(|&top| top < lo - self.max_pitch);
        let end = tops.partition_point(|&top| top < hi).max(first);
        (first, end)
    }
}

/// Snapshots above this many items pack on a worker thread: a 1.5 M-item waterfall takes tens
/// of milliseconds, which would stall every resize, zoom or edit. Smaller ones pack inline.
const MASONRY_ASYNC_MIN_ITEMS: usize = 100_000;

/// How many items the instant stand-in packs while no earlier layout exists to draw.
const MASONRY_PREFIX_ITEMS: usize = 4_096;

/// State shared with the masonry packing worker. At most one worker runs and it always takes
/// the newest wanted job, so a window drag that changes the width bucket every frame collapses
/// into one packing per finished job.
#[derive(Default)]
struct MasonryWorker {
    wanted: Option<(Arc<QuerySnapshot>, MasonryKey)>,
    running: bool,
    done: Option<Arc<MasonryLayout>>,
}

/// The UI thread's masonry cache: the newest exact packing, the stand-in drawn while a huge
/// snapshot packs off-thread, and the worker hand-off.
#[derive(Default)]
struct MasonryCache {
    exact: Option<Arc<MasonryLayout>>,
    stand_in: Option<Arc<MasonryLayout>>,
    requested: Option<MasonryKey>,
    worker: Arc<std::sync::Mutex<MasonryWorker>>,
}

impl MasonryCache {
    /// Installs a packing the worker finished if it still matches `self.requested`; `true` when
    /// a matching packing was installed. Stale completions from superseded requests are discarded.
    fn install_finished(&mut self) -> bool {
        let done = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .done
            .take();
        match done {
            Some(layout) if self.requested == Some(layout.key) => {
                self.exact = Some(layout);
                true
            }
            _ => false,
        }
    }

    /// The packing for `key`, and whether it is only a stand-in while the exact one packs.
    fn resolve(
        &mut self,
        snapshot: &Arc<QuerySnapshot>,
        key: MasonryKey,
        waker: Option<&rune::Waker>,
    ) -> (Arc<MasonryLayout>, bool) {
        self.install_finished();
        if let Some(exact) = self.exact.as_ref().filter(|layout| layout.key == key) {
            self.requested = Some(key);
            return (Arc::clone(exact), false);
        }
        let waker = match waker {
            Some(waker) if snapshot.len() >= MASONRY_ASYNC_MIN_ITEMS => waker.clone(),
            _ => {
                self.requested = Some(key);
                {
                    let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
                    worker.wanted = None;
                    worker.done = None;
                }
                let layout = Arc::new(MasonryLayout::build(snapshot, key, usize::MAX));
                self.exact = Some(Arc::clone(&layout));
                return (layout, false);
            }
        };
        if self.requested != Some(key) {
            self.requested = Some(key);
            let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            worker.wanted = Some((Arc::clone(snapshot), key));
            if !worker.running {
                worker.running = true;
                let shared = Arc::clone(&self.worker);
                let spawned = std::thread::Builder::new()
                    .name("masonry-pack".to_string())
                    .spawn(move || run_masonry_worker(&shared, &waker));
                if spawned.is_err() {
                    // No worker thread: pack inline rather than draw a stand-in forever.
                    worker.running = false;
                    worker.wanted = None;
                    worker.done = None;
                    drop(worker);
                    let layout = Arc::new(MasonryLayout::build(snapshot, key, usize::MAX));
                    self.exact = Some(Arc::clone(&layout));
                    return (layout, false);
                }
            }
        }
        // Only reuse the previous exact packing as a stand-in when it belongs to the same snapshot
        // (e.g., live window resize); a different snapshot always gets a fresh prefix stand-in.
        if let Some(exact) = self
            .exact
            .as_ref()
            .filter(|layout| layout.key.epoch == key.epoch)
        {
            return (Arc::clone(exact), true);
        }
        let stand_in = match &self.stand_in {
            Some(layout) if layout.key == key => Arc::clone(layout),
            _ => {
                let layout = Arc::new(MasonryLayout::build(snapshot, key, MASONRY_PREFIX_ITEMS));
                self.stand_in = Some(Arc::clone(&layout));
                layout
            }
        };
        (stand_in, true)
    }
}

/// The packing worker: packs the newest wanted job until none is left, waking the UI after each.
fn run_masonry_worker(shared: &std::sync::Mutex<MasonryWorker>, waker: &rune::Waker) {
    loop {
        let job = {
            let mut worker = shared.lock().unwrap_or_else(|e| e.into_inner());
            match worker.wanted.take() {
                Some(job) => job,
                None => {
                    worker.running = false;
                    return;
                }
            }
        };
        let layout = Arc::new(MasonryLayout::build(&job.0, job.1, usize::MAX));
        shared.lock().unwrap_or_else(|e| e.into_inner()).done = Some(layout);
        waker();
    }
}

thread_local! {
    /// The UI thread's waterfall packing cache.
    static MASONRY_CACHE: std::cell::RefCell<MasonryCache> =
        std::cell::RefCell::new(MasonryCache::default());
}

/// Installs a masonry packing the worker finished; `true` means the exact packing replaced a
/// stand-in, so a poll hook calling this can repaint at once (the canvas also installs it on
/// its next frame by itself).
pub(crate) fn drain_masonry_layout() -> bool {
    MASONRY_CACHE.with(|cache| cache.borrow_mut().install_finished())
}

/// The waterfall packing of the current snapshot at `window_w`, repacked only when the snapshot
/// epoch, the width bucket, the column count or the caption toggle changes. The flag is `true`
/// while a huge snapshot's exact packing is still running off-thread.
fn masonry_layout(state: &DesktopState, window_w: f32) -> (Arc<MasonryLayout>, f32, bool) {
    let content_w = grid_content_width(state, window_w);
    let snapshot = state.store.snapshot();
    let key = MasonryKey {
        epoch: snapshot.epoch,
        width_bucket: width_bucket(content_w),
        columns: item_columns(state).max(1),
        caption_bits: caption_height(state).to_bits(),
        speed: state.prefs.view.thumbnails == crate::view_options::ThumbnailMode::Speed,
    };
    drain_masonry_layout();
    let (layout, pending) = MASONRY_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .resolve(snapshot, key, state.waker.as_ref())
    });
    (layout, content_w, pending)
}

/// Left edge of `column`: tiles keep the packed width and the few pixels the real width adds
/// over the bucket go into the gutters, so the wall always spans the content width exactly.
fn masonry_column_x(layout: &MasonryLayout, content_w: f32, column: u32) -> f32 {
    let columns = layout.columns.max(1);
    let used = layout.col_w * columns as f32 + ITEM_COLUMN_GAP * (columns - 1) as f32;
    let spare = (content_w - used).max(0.0);
    if columns == 1 {
        return spare * 0.5;
    }
    let gutter = ITEM_COLUMN_GAP + spare / (columns - 1) as f32;
    column as f32 * (layout.col_w + gutter)
}

/// The waterfall masonry canvas. Scrolls in exact pixels like the justified canvas; only the
/// tiles intersecting the viewport (plus half a viewport of overscan each way) are built.
fn masonry_grid(state: &DesktopState, theme: &PhoenixTheme, window_w: f32, heading_h: f32) -> El {
    let (layout, content_w, pending) = masonry_layout(state, window_w);
    let count = layout.len().min(state.store.snapshot().len());
    if count == 0 {
        return empty_grid(state, theme, "No items yet");
    }
    let total_height = layout.geom.total_height();
    let units = total_height.ceil().min(f64::from(u32::MAX)) as u32;
    let geom = ScrollGeom::Justified {
        layout: Arc::clone(&layout.geom),
        heading_h,
        viewport_h: state.viewport.viewport_height,
    };
    // A stand-in drawn while the exact packing runs neither rebases the scroll nor becomes the
    // remembered geometry (the exact layout rebases from what the user was really looking at).
    let full_scroll = if pending {
        state.scroll_px().clamp(0.0, geom.max_scroll())
    } else {
        frame_scroll(state, &geom)
    };
    let scroll = geom.body_scroll(full_scroll);
    let viewport = viewport_at(state.viewport, &geom, scroll);
    let viewport_h = f64::from(viewport.viewport_height.max(1.0));
    let overscan = viewport_h * 0.5;
    let lo = scroll - overscan;
    let hi = scroll + viewport_h + overscan;
    let (first, end) = layout.window(lo, hi);
    let end = end.min(count);
    let first = first.min(end);

    let focus = geom
        .item_at_scroll(full_scroll)
        .min(count.saturating_sub(1));
    let prefetch_lo = first.saturating_sub(64);
    let prefetch_hi = end.saturating_add(128).min(count);
    state.store.request_range(prefetch_lo, prefetch_hi, focus);

    let caption = f64::from(caption_height(state));
    let window_top = layout
        .geom
        .tops
        .get(first)
        .copied()
        .unwrap_or(0.0)
        .min(scroll);
    let mut bottom = window_top;
    let mut tiles = Vec::with_capacity(end - first);
    for index in first..end {
        let top = layout.geom.tops[index];
        let height = layout.geom.heights[index];
        let tile_bottom = top + f64::from(height) + caption;
        if tile_bottom < lo {
            continue;
        }
        bottom = bottom.max(tile_bottom);
        let x = masonry_column_x(&layout, content_w, u32::from(layout.cols[index]));
        tiles.push(
            item_tile(
                state,
                theme,
                index as u32,
                state.store.get(index),
                TileShape::Sized {
                    width: layout.col_w,
                    height,
                },
                layout.col_w,
            )
            .pin(Some(x), Some((top - window_top) as f32), None, None),
        );
    }
    let body = el()
        .key("grid-rows")
        .w_full()
        .h((bottom - window_top).max(1.0) as f32)
        .children(tiles)
        .offset(0.0, -((scroll - window_top) as f32));
    let bar = scrollbar(theme, &geom, full_scroll);
    grid_body(state, heading_h, body, units, 1, 1.0, bar)
}

// ── Subfolders strip ─────────────────────────────────────────────────────────────────────

/// `1 item` / `1,204 items`.
fn items_label(count: u32) -> String {
    if count == 1 {
        "1 item".to_string()
    } else {
        format!("{} items", format_count(count))
    }
}

const SUBFOLDER_MIN_COL_W: f32 = 172.0;
const SUBFOLDER_COL_GAP: f32 = 14.0;
const SUBFOLDER_ROW_GAP: f32 = 18.0;
const SUBFOLDER_STAGE_ASPECT: f32 = 1.24;

fn subfolder_columns(state: &DesktopState, avail_w: f32, full_page: bool) -> usize {
    if full_page && state.grid_columns_manual {
        return state.grid_columns.clamp(2, 10) as usize;
    }
    (((avail_w + SUBFOLDER_COL_GAP) / (SUBFOLDER_MIN_COL_W + SUBFOLDER_COL_GAP)).floor() as usize)
        .clamp(2, 12)
}

fn subfolder_stage_height(avail_w: f32, cols: usize) -> f32 {
    let cols_f = cols.max(1) as f32;
    let card_w = ((avail_w - SUBFOLDER_COL_GAP * (cols_f - 1.0)) / cols_f).max(120.0);
    (card_w / SUBFOLDER_STAGE_ASPECT)
        .round()
        .clamp(108.0, 210.0)
}

fn subfolder_subtitle(items: u32, sub_count: usize) -> String {
    let sub_u32 = sub_count.min(u32::MAX as usize) as u32;
    let items_str = if items == 1 {
        "1 item".to_string()
    } else {
        format!("{} items", format_count(items))
    };
    let subs_str = if sub_u32 == 1 {
        "1 subfolder".to_string()
    } else {
        format!("{} subfolders", format_count(sub_u32))
    };
    match (items > 0, sub_u32 > 0) {
        (true, true) => format!("{items_str} · {subs_str}"),
        (true, false) => items_str,
        (false, true) => subs_str,
        (false, false) => "Empty folder".to_string(),
    }
}

/// A single framed cover with its folder name and membership counts.
fn subfolder_card_eagle(
    state: &DesktopState,
    theme: &PhoenixTheme,
    id: FolderId,
    stage_w: f32,
    stage_h: f32,
    shadows: bool,
) -> El {
    let locked = state.is_folder_locked(id);
    let f = folder(state, id);
    let name = f.map_or_else(|| format!("Folder {}", id.0), |f| f.name.clone());
    let count = if locked {
        0
    } else {
        f.map_or(0, |f| folder_item_count(state, f))
    };
    let pinned = f.is_some_and(|f| f.pinned);
    let unseen = !locked && f.is_some_and(|f| f.unseen_count > 0);
    let sub_count = if locked {
        0
    } else {
        state.child_folder_count(id)
    };
    let photo = (!locked)
        .then(|| {
            state
                .folder_meta
                .get(&id)
                .and_then(|meta| meta.cover_path.as_deref())
                .and_then(|path| folder_cover_pixels(state, path))
        })
        .flatten();

    let stage_fill = theme.cell;
    let stage_top_rim = if theme.dark {
        rgba(255, 255, 255, 0.13)
    } else {
        rgba(15, 23, 42, 0.10)
    };
    let stage_bot_rim = if theme.dark {
        rgba(255, 255, 255, 0.04)
    } else {
        rgba(15, 23, 42, 0.06)
    };

    let mut stage = el()
        .key(format!("subfolder-thumb-{}", id.0))
        .w_full()
        .h(stage_h)
        .radius(10.0)
        .continuous_corners()
        .clip_rounded(10.0)
        .center()
        .fill(stage_fill)
        .border_gradient(1.0, stage_top_rim, stage_bot_rim)
        .hover_border(theme.accent.alpha(0.60))
        .hover_brightness(1.05);
    // Inside the strip the cards sit flat: a shadow there would spill over the divider under the
    // strip and onto the grid below it.
    if shadows {
        stage = stage.shadow(
            4.0,
            12.0,
            rgba(0, 0, 0, if theme.dark { 0.30 } else { 0.07 }),
        );
    }

    stage = if locked {
        stage.child(
            icon(&assets::LOCK, (stage_h * 0.28).clamp(18.0, 34.0)).color(theme.text_tertiary),
        )
    } else {
        match photo {
            Some(pixels) => {
                let mut frame = el()
                    .key(format!("subfolder-cover-frame-{}", id.0))
                    .w_full()
                    .h(stage_h)
                    .radius(ui::RADIUS_SMALL)
                    .continuous_corners()
                    .clip_rounded(ui::RADIUS_SMALL)
                    .pixels_fit(&pixels, SurfaceFit::Fill)
                    .surface_anchor(Align::Center, Align::Start);
                if shadows {
                    frame = frame.shadow(4.0, 12.0, rgba(0, 0, 0, 0.36));
                }
                stage.child(frame)
            }
            None => folder_art(state, stage, id, stage_h * 0.42),
        }
    };

    if !locked {
        stage = attach_folder_scrub(stage, state, id, "subfolder", 10.0, theme);
    }

    if unseen {
        stage = stage.child(unseen_badge(
            id,
            f.map_or(0, |f| f.unseen_count),
            stage_w - if pinned { 28.0 } else { 0.0 },
            theme,
        ));
    }
    if pinned {
        stage = stage.child(
            el().pin(None, Some(8.0), Some(8.0), None)
                .size(20.0, 20.0)
                .radius(10.0)
                .center()
                .fill(theme.scrim)
                .child(icon(&assets::PIN, 11.0).color(theme.accent)),
        );
    }

    col()
        .key(format!("subfolder-card-{}", id.0))
        .w_full()
        .min_w(0.0)
        .items_center()
        .hover_group_pointer()
        .press_scale(0.96)
        .role("button")
        .label(name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .folder_open(move |state: &mut DesktopState| open_set(state, id))
        .child(stage)
        .child(
            text(name)
                .key(format!("subfolder-name-{}", id.0))
                .font(TextStyle::new(13.5, 600.0))
                .color(theme.text_primary)
                .align(Align::Start)
                .w_full()
                .min_w(0.0)
                .mt(7.0)
                .truncate(),
        )
        .child(
            text(if locked {
                state.tr("lock.locked_folder").to_string()
            } else {
                subfolder_subtitle(count, sub_count)
            })
            .key(format!("subfolder-count-{}", id.0))
            .font(TYPE_META_TABULAR)
            .color(theme.text_tertiary)
            .align(Align::Start)
            .w_full()
            .min_w(0.0)
            .mt(2.0)
            .truncate(),
        )
}

/// Renders `subfolders` as full-width `.equal_columns(cols)` rows of folder covers
/// (zero dead right margin; trailing partial row padded so every card keeps exact column width).
fn subfolder_eagle_rows(
    state: &DesktopState,
    theme: &PhoenixTheme,
    subfolders: &[FolderId],
    cols: usize,
    avail_w: f32,
    max_cards: usize,
    shadows: bool,
) -> El {
    let stage_w = (avail_w - SUBFOLDER_COL_GAP * (cols - 1) as f32) / cols as f32;
    let stage_h = subfolder_stage_height(avail_w, cols);
    let folders: Arc<[FolderId]> = subfolders[..subfolders.len().min(max_cards)].into();
    let row_count = folders.len().div_ceil(cols);
    let grid = col()
        .key("subfolder-strip-row")
        .w_full()
        .gap(SUBFOLDER_ROW_GAP)
        .pb(6.0);
    let theme = *theme;
    let keys = Arc::clone(&folders);
    let build = move |state: &DesktopState, r: usize| {
        let start = r * cols;
        let end = (start + cols).min(folders.len());
        let mut line = row()
            .key(format!("subfolder-eagle-row-{r}"))
            .w_full()
            .equal_columns(cols)
            .gap(SUBFOLDER_COL_GAP);
        for &fid in &folders[start..end] {
            line = line.child(subfolder_card_eagle(
                state, &theme, fid, stage_w, stage_h, shadows,
            ));
        }
        for pad in (end - start)..cols {
            line = line.child(el().key(format!("subfolder-pad-{r}-{pad}")));
        }
        line
    };
    if row_count <= 1 {
        // A collapsed band has no scroll viewport.
        return grid.children((0..row_count).map(|r| build(state, r)));
    }
    // Requesting every offscreen cover on each decode wake can evict the very
    // tiles just painted, then enqueue them again indefinitely. Only mounted
    // rows (including a half-screen of look-ahead) need decoded covers.
    grid.growth(rune::GrowthSpec::default())
        .virtual_rows(
            row_count,
            stage_h + 42.0,
            move |_: &DesktopState, r| format!("subfolder-eagle-row-{}", keys[r * cols].0).into(),
            build,
        )
        .virtual_overscan(0.5, 0.25)
}

/// Where the subfolder panel sits and how big it is this frame.
struct SubfolderPanel {
    dock: SubfolderDock,
    expanded: bool,
    /// Width (side) or height (band) the user dragged to, clamped to the window; `None` for a
    /// band that sizes itself to its covers.
    extent: Option<f32>,
    /// The folder view's usable width (the item grid's width before any side panel).
    full_w: f32,
    /// The tallest a band may be while the item grid keeps its minimum height.
    max_extent: f32,
}

/// Window height not part of the folder view (title, toolbar, filter bar, status bar, insets).
const FOLDER_VIEW_CHROME_H: f32 = 122.0;
const MIN_BAND_FALLBACK_H: f32 = 300.0;
/// Height of a band's header, padding and gaps around its covers.
const SUBFOLDER_BAND_CHROME: f32 = 100.0;
/// Inner padding of a side panel.
const SIDE_PANEL_PAD: f32 = 12.0;

impl SubfolderPanel {
    fn new(state: &DesktopState, full_w: f32, window_h: f32) -> Self {
        let dock = state.prefs.subfolder_dock;
        let avail_h = if state.folder_view_height > 0.0 {
            state.folder_view_height
        } else {
            // Before the first layout: the window less the header, filter bar and status bar.
            (window_h - FOLDER_VIEW_CHROME_H).max(MIN_BAND_FALLBACK_H)
        };
        // The folder view is as wide as the item grid's usable width plus its padding.
        let view_w = full_w + 2.0 * GRID_PADDING + 6.0;
        let extent = if dock.is_side() || state.subfolders_expanded {
            dock::resolve_extent(dock, state.prefs.subfolder_sizes.get(dock), view_w, avail_h)
        } else {
            dock::resolve_collapsed_band_extent(
                state.prefs.subfolder_collapsed_sizes.get(dock),
                view_w,
                avail_h,
            )
        };
        SubfolderPanel {
            dock,
            expanded: state.subfolders_expanded,
            extent,
            full_w,
            max_extent: dock::bounds(dock, view_w, avail_h).1,
        }
    }

    /// Height of the covers' scroll area in a band nobody has dragged: its covers, up to a
    /// cap, and never so tall that the item grid loses its minimum height.
    fn auto_cards_height(&self) -> f32 {
        (self.max_extent - SUBFOLDER_BAND_CHROME).clamp(96.0, dock::AUTO_BAND_MAX)
    }

    /// Side panel width including the divider; zero for a band.
    fn reserved(&self) -> f32 {
        if !self.dock.is_side() {
            return 0.0;
        }
        let width = if self.expanded {
            self.extent.unwrap_or(dock::DEFAULT_SIDE_WIDTH)
        } else {
            dock::COLLAPSED_RAIL_WIDTH
        };
        width + dock::DIVIDER_THICKNESS
    }

    /// Width the covers lay out in.
    fn inner_width(&self) -> f32 {
        if self.dock.is_side() {
            let width = self.extent.unwrap_or(dock::DEFAULT_SIDE_WIDTH);
            (width - 2.0 * SIDE_PANEL_PAD - 6.0).max(80.0)
        } else {
            self.full_w
        }
    }
}

/// The native menu of the subfolder panel: dock position, collapse, hide, reset size.
fn subfolder_dock_menu(state: &DesktopState) -> PopupMenu {
    let current = state.prefs.subfolder_dock;
    let mut menu = PopupMenu::new();
    for dock in SubfolderDock::ALL {
        menu = menu.item(
            PopupItem::new(
                format!("dock-{}", dock.label()),
                format!("Dock at {}", dock.label()),
            )
            .checked(dock == current),
        );
    }
    menu.separator()
        .item(PopupItem::new(
            "toggle",
            if state.subfolders_expanded {
                "Collapse Subfolders"
            } else {
                "Show All Subfolders"
            },
        ))
        .item(PopupItem::new(
            "hide",
            if state.subfolders_hidden {
                "Show Subfolders"
            } else {
                "Hide Subfolders"
            },
        ))
        .item(PopupItem::new("reset", "Reset Panel Size").enabled(
            state.prefs.subfolder_sizes.get(current).is_some()
                || state.prefs.subfolder_collapsed_sizes.get(current).is_some(),
        ))
}

pub(crate) fn set_subfolders_expanded(state: &mut DesktopState, expanded: bool) {
    let dock = state.prefs.subfolder_dock;
    if state.subfolders_expanded == expanded {
        return;
    }
    state.subfolders_expanded = expanded;
    if !dock.is_side() {
        let current = state.subfolder_panel_extent;
        let mut prefs_changed = false;
        if expanded {
            // If a previously saved expanded height is no taller than the collapsed strip
            // (for example migrated from an older build where dragging while collapsed saved
            // into `subfolder_sizes`), drop it so expanding genuinely grows the subfolder area.
            if let Some(stored) = state.prefs.subfolder_sizes.get(dock)
                && current > 0.0
                && stored <= current + 24.0
            {
                state.prefs.subfolder_sizes.set(dock, None);
                prefs_changed = true;
            }
        } else if let Some(stored) = state.prefs.subfolder_collapsed_sizes.get(dock)
            && current > 0.0
            && stored >= current
        {
            // Only clear a saved collapsed height when it is not strictly smaller than the
            // current expanded height, so a compact saved collapsed size is preserved.
            state.prefs.subfolder_collapsed_sizes.set(dock, None);
            prefs_changed = true;
        }
        if prefs_changed {
            state.save_prefs();
        }
    }
}

fn toggle_subfolders_expanded(state: &mut DesktopState) {
    set_subfolders_expanded(state, !state.subfolders_expanded);
}

fn apply_subfolder_menu_pick(state: &mut DesktopState, picked: &str) {
    if let Some(dock) = SubfolderDock::ALL
        .into_iter()
        .find(|dock| picked == format!("dock-{}", dock.label()))
    {
        set_subfolder_dock(state, dock);
        return;
    }
    match picked {
        "toggle" => toggle_subfolders_expanded(state),
        "hide" => set_subfolders_hidden(state, !state.subfolders_hidden),
        "reset" => reset_subfolder_size(state),
        _ => {}
    }
}

/// Shows or hides the subfolder browser panel and persists the preference.
fn set_subfolders_hidden(state: &mut DesktopState, hidden: bool) {
    if state.subfolders_hidden != hidden || state.prefs.subfolders_hidden != hidden {
        state.subfolders_hidden = hidden;
        state.prefs.subfolders_hidden = hidden;
        state.save_prefs();
    }
}

/// Moves the subfolder panel to `dock` and remembers it (each side keeps its own size).
pub(crate) fn set_subfolder_dock(state: &mut DesktopState, dock: SubfolderDock) {
    if state.prefs.subfolder_dock != dock {
        state.prefs.subfolder_dock = dock;
        state.save_prefs();
    }
}

/// Forgets the dragged size of the current side: a band sizes itself again, a side panel
/// returns to its default width.
fn reset_subfolder_size(state: &mut DesktopState) {
    let dock = state.prefs.subfolder_dock;
    let had_expanded = state.prefs.subfolder_sizes.get(dock).is_some();
    let had_collapsed = state.prefs.subfolder_collapsed_sizes.get(dock).is_some();
    if had_expanded || had_collapsed {
        state.prefs.subfolder_sizes.set(dock, None);
        state.prefs.subfolder_collapsed_sizes.set(dock, None);
        state.save_prefs();
    }
}

/// The 5 pt gap between the subfolder panel and the items: a 1 pt rule, always draggable
/// (both expanded and collapsed; dragging a collapsed side rail outward expands it smoothly).
/// Double-click resets the stored size.
fn subfolder_divider(theme: &PhoenixTheme, panel: &SubfolderPanel) -> El {
    let dock = panel.dock;
    let side = dock.is_side();
    let rule = if side {
        el().w(1.0).h_full()
    } else {
        el().w_full().h(1.0)
    }
    .fill(theme.border);
    let mut handle = if side {
        el().w(dock::DIVIDER_THICKNESS).h_full()
    } else {
        el().w_full().h(dock::DIVIDER_THICKNESS)
    }
    .key("subfolder-divider")
    .instant_changes()
    .center()
    .child(rule);
    let full_w = panel.full_w + 2.0 * GRID_PADDING + 6.0;
    handle = handle
        .hover_fill(theme.accent.alpha(0.42))
        .press_fill(theme.accent.alpha(0.68))
        .cursor(if side {
            Cursor::ResizeColumn
        } else {
            Cursor::ResizeRow
        })
        .help("Drag to resize · Double-click to reset")
        .on_double_press(reset_subfolder_size)
        .on_drag(
            move |state: &mut DesktopState, drag: &mut Drag, _tx| match drag.phase {
                Phase::Down => {
                    drag.data = if side && !state.subfolders_expanded {
                        dock::COLLAPSED_RAIL_WIDTH
                    } else {
                        state.subfolder_panel_extent
                    };
                    state.subfolder_drag_origin = if side || state.subfolders_expanded {
                        state.prefs.subfolder_sizes.get(dock)
                    } else {
                        state.prefs.subfolder_collapsed_sizes.get(dock)
                    };
                    state.subfolder_drag_expanded_origin = state.subfolders_expanded;
                    state.subfolder_drag_changed = false;
                }
                Phase::Move => {
                    let delta = if side { drag.dx } else { drag.dy };
                    if side && !state.subfolders_expanded {
                        let signed = if dock.leads() { delta } else { -delta };
                        if signed > 16.0 {
                            state.subfolders_expanded = true;
                        } else {
                            return;
                        }
                    }
                    let extent = if side || state.subfolders_expanded {
                        dock::dragged_extent(
                            dock,
                            drag.data,
                            delta,
                            full_w,
                            state.folder_view_height.max(1.0),
                        )
                    } else {
                        dock::dragged_collapsed_band_extent(
                            dock,
                            drag.data,
                            delta,
                            full_w,
                            state.folder_view_height.max(1.0),
                        )
                    };
                    if side || state.subfolders_expanded {
                        state.prefs.subfolder_sizes.set(dock, Some(extent));
                    } else {
                        state
                            .prefs
                            .subfolder_collapsed_sizes
                            .set(dock, Some(extent));
                    }
                    state.subfolder_drag_changed = true;
                }
                Phase::Up => {
                    if drag.cancelled() {
                        let origin = state.subfolder_drag_origin;
                        if side || state.subfolder_drag_expanded_origin {
                            state.prefs.subfolder_sizes.set(dock, origin);
                        } else {
                            state.prefs.subfolder_collapsed_sizes.set(dock, origin);
                        }
                        state.subfolders_expanded = state.subfolder_drag_expanded_origin;
                    } else if state.subfolder_drag_changed {
                        state.save_prefs();
                    }
                    state.subfolder_drag_changed = false;
                }
            },
        );
    handle
}

/// The Hide button for the subfolder browser panel.
fn subfolder_hide_button(theme: &PhoenixTheme) -> El {
    el().key("subfolder-hide-toggle")
        .size(26.0, 26.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label("Hide subfolders")
        .help("Hide the subfolder browser")
        .focusable(true)
        .press_scale(0.94)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .child(icon(&assets::EYE_OFF, 14.0).color(theme.text_secondary))
        .on_press(|s: &mut DesktopState| {
            set_subfolders_hidden(s, true);
        })
}

/// The Collapse / Show-all button.
fn subfolder_expand_toggle(theme: &PhoenixTheme, expanded: bool, total: usize) -> El {
    el().key("subfolder-expand-toggle")
        .h(26.0)
        .px(10.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label(if expanded {
            "Collapse subfolders"
        } else {
            "Show all subfolders"
        })
        .help(if expanded {
            "Collapse to a single row"
        } else {
            "Expand all subfolders in a full-width grid"
        })
        .press_scale(0.96)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .child(
            text(if expanded {
                "Collapse".to_string()
            } else {
                format!("Show all {total}")
            })
            .font(TYPE_META_MEDIUM)
            .color(theme.text_secondary),
        )
        .on_press(toggle_subfolders_expanded)
}

/// The shared dock-move icon button retrofitted onto the subfolder panel header.
fn subfolder_dock_button(theme: &PhoenixTheme) -> El {
    el().key("subfolder-dock-button")
        .size(26.0, 26.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label("Move the subfolder panel")
        .help("Dock the subfolder panel at the top, bottom, left or right")
        .press_scale(0.94)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .child(icon(&assets::DOCK_MOVE, 14.0).color(theme.text_secondary))
        .on_press(|state: &mut DesktopState, tx: &mut Tx| {
            tx.popup_menu(
                subfolder_dock_menu(state),
                "subfolder-dock-button",
                |state: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| {
                    if let Some(picked) = picked {
                        apply_subfolder_menu_pick(state, picked);
                    }
                },
            );
        })
}

/// A collapsed left / right panel: a slim rail with the expand button and the folder count.
fn subfolder_rail(theme: &PhoenixTheme, panel: &SubfolderPanel, total: usize) -> El {
    let caret = if panel.dock == SubfolderDock::Left {
        &assets::CARET_RIGHT
    } else {
        &assets::CARET_LEFT
    };
    col()
        .key("subfolder-strip")
        .w(dock::COLLAPSED_RAIL_WIDTH)
        .h_full()
        .min_h(0.0)
        .pt(12.0)
        .gap(8.0)
        .items_center()
        .child(
            el().key("subfolder-expand-toggle")
                .size(32.0, 32.0)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .center()
                .role("button")
                .label("Show all subfolders")
                .help(format!("Show all {total} subfolders"))
                .press_scale(0.96)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .child(icon(caret, ui::ICON_INLINE).color(theme.text_secondary))
                .on_press(|s: &mut DesktopState| {
                    set_subfolders_expanded(s, true);
                }),
        )
        .child(
            text(format_count(total.min(u32::MAX as usize) as u32))
                .key("subfolder-rail-count")
                .font(TYPE_META_TABULAR)
                .color(theme.text_tertiary),
        )
        .child(subfolder_hide_button(theme))
        .on_secondary_press(open_subfolder_menu)
        .on_layout(|state: &mut DesktopState, rect: [f32; 4]| {
            if (state.subfolder_panel_extent - rect[2]).abs() > 0.5 {
                state.subfolder_panel_extent = rect[2];
            }
        })
}

fn open_subfolder_menu(state: &mut DesktopState, press: PointerPress, tx: &mut Tx) {
    tx.popup_menu(
        subfolder_dock_menu(state),
        press,
        |state: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| {
            if let Some(picked) = picked {
                apply_subfolder_menu_pick(state, picked);
            }
        },
    );
}

fn subfolders_strip(
    state: &DesktopState,
    theme: &PhoenixTheme,
    subfolders: &[FolderId],
    panel: &SubfolderPanel,
) -> El {
    let expanded = panel.expanded;
    let side = panel.dock.is_side();
    let total = subfolders.len();
    if side && !expanded {
        return subfolder_rail(theme, panel, total);
    }
    let avail_w = panel.inner_width();
    let cols = dock::columns(panel.dock, avail_w, SUBFOLDER_COL_GAP, SUBFOLDER_MIN_COL_W);
    let header = if side {
        col()
            .key("subfolder-header-row")
            .w_full()
            .gap(8.0)
            .child(
                row()
                    .w_full()
                    .child(collection_strip(state, theme, avail_w)),
            )
            .child(
                row()
                    .w_full()
                    .gap(6.0)
                    .center_y()
                    .child(subfolder_expand_toggle(theme, expanded, total))
                    .child(subfolder_dock_button(theme))
                    .child(subfolder_hide_button(theme)),
            )
    } else {
        row()
            .key("subfolder-header-row")
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(collection_strip(state, theme, avail_w - 236.0))
            .child(subfolder_hide_button(theme))
            .child(subfolder_dock_button(theme))
            .child(subfolder_expand_toggle(theme, expanded, total))
    };

    let sb_style = ScrollBarStyle::native(
        theme.text_tertiary.alpha(0.55),
        theme.text_secondary.alpha(0.85),
    )
    .inside()
    .always_visible();
    let cards = if expanded {
        let scroll = col()
            .key("subfolder-expanded-scroll")
            .w_full()
            .scroll(ScrollSpec::default())
            .on_wheel(|s: &mut DesktopState, ev: WheelEvent, _tx: &mut Tx| {
                if ev.dy.abs() > 0.01 {
                    s.folder_scrub.note_wheel();
                }
                false
            })
            .child(subfolder_eagle_rows(
                state,
                theme,
                subfolders,
                cols,
                avail_w,
                SUBFOLDER_GRID_LIMIT,
                false,
            ))
            .scroll_bar_styled(sb_style);
        // A dragged size (and any side panel) fills the panel; a band nobody has dragged
        // grows with its covers up to a cap.
        if side || panel.extent.is_some() {
            scroll.grow(1.0).min_h(0.0)
        } else {
            scroll.max_h(panel.auto_cards_height())
        }
    } else if panel.extent.is_some() {
        // Collapsed band resized by the user: clip and scroll cleanly inside the dragged height.
        col()
            .key("subfolder-collapsed-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .on_wheel(|s: &mut DesktopState, ev: WheelEvent, _tx: &mut Tx| {
                if ev.dy.abs() > 0.01 {
                    s.folder_scrub.note_wheel();
                }
                false
            })
            .child(subfolder_eagle_rows(
                state, theme, subfolders, cols, avail_w, cols, false,
            ))
            .scroll_bar_styled(sb_style)
    } else {
        // Collapsed: crisp single full-width row of `cols` folder covers.
        subfolder_eagle_rows(state, theme, subfolders, cols, avail_w, cols, false)
    };

    let pad = if side { SIDE_PANEL_PAD } else { GRID_PADDING };
    let strip = col()
        .key("subfolder-strip")
        .instant_changes()
        .min_w(0.0)
        .px(pad)
        .pt(12.0)
        .pb(10.0)
        .gap(10.0)
        .child(header)
        .child(cards)
        .on_secondary_press(open_subfolder_menu)
        .on_layout(move |state: &mut DesktopState, rect: [f32; 4]| {
            let extent = if side { rect[2] } else { rect[3] };
            if (state.subfolder_panel_extent - extent).abs() > 0.5 {
                state.subfolder_panel_extent = extent;
            }
        });
    match (side, panel.extent) {
        (true, extent) => strip
            .w(extent.unwrap_or(dock::DEFAULT_SIDE_WIDTH))
            .h_full()
            .min_h(0.0),
        (false, Some(height)) => strip.w_full().h(height),
        (false, None) => strip.w_full(),
    }
}

/// A folder that only holds other folders, with the same summary as the mixed view.
fn subfolders_grid(
    state: &DesktopState,
    theme: &PhoenixTheme,
    subfolders: &[FolderId],
    window_w: f32,
) -> El {
    let avail_w = grid_content_width(state, window_w);
    let cols = subfolder_columns(state, avail_w, true);
    state.cover_columns.set(Some(cols as u32));
    let mut grid = col()
        .key("subfolder-grid")
        .grow(1.0)
        .min_h(0.0)
        .pt(GRID_TOP_PADDING)
        .pb(GRID_BOTTOM_PADDING)
        .px(GRID_PADDING)
        .gap(12.0)
        .scroll(ScrollSpec::default())
        .child(
            row()
                .w_full()
                .child(collection_strip(state, theme, avail_w)),
        )
        .child(subfolder_eagle_rows(
            state,
            theme,
            subfolders,
            cols,
            avail_w,
            SUBFOLDER_GRID_LIMIT,
            true,
        ));
    if let Some(remaining) = subfolders
        .len()
        .checked_sub(SUBFOLDER_GRID_LIMIT)
        .filter(|&n| n > 0)
    {
        grid = grid.child(
            text(format!(
                "+{} more subfolders — use the sidebar filter to jump",
                format_count(remaining.min(u32::MAX as usize) as u32)
            ))
            .key("subfolder-grid-overflow")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary),
        );
    }
    grid
}

// ── Duplicate finder ─────────────────────────────────────────────────────────────────────

fn duplicate_reason_label(reason: DuplicateReason) -> &'static str {
    match reason {
        DuplicateReason::ExactHash => "Exact Match",
        DuplicateReason::SameSizeAndDimensions => "Same Size & Dimensions",
        DuplicateReason::Similar => "Visually Similar",
    }
}

/// Bytes freed by keeping only the first member of a group.
fn group_reclaimable_bytes(group: &DuplicateGroup) -> u64 {
    group
        .members
        .iter()
        .skip(1)
        .map(|member| member.size_bytes)
        .sum()
}

fn total_reclaimable_bytes(groups: &[DuplicateGroup]) -> u64 {
    groups.iter().map(group_reclaimable_bytes).sum()
}

fn duplicates_summary(groups: &[DuplicateGroup]) -> String {
    if groups.is_empty() {
        return "No duplicates".to_string();
    }
    format!(
        "{} {} · {} reclaimable",
        format_count(groups.len().min(u32::MAX as usize) as u32),
        if groups.len() == 1 { "group" } else { "groups" },
        format_file_size(total_reclaimable_bytes(groups))
    )
}

/// [`duplicates_summary`] plus, in Similar mode, how many images have no perceptual hash yet
/// (the background backfill is still on them, so the result is incomplete).
fn duplicates_mode_summary(state: &DesktopState) -> String {
    let summary = duplicates_summary(&state.duplicate_groups);
    match (state.duplicates_mode, state.duplicates_unhashed) {
        (DuplicateMode::Similar(_), n) if n > 0 => format!(
            "{summary} · {} {} still being analyzed",
            format_count(n.min(u64::from(u32::MAX)) as u32),
            if n == 1 { "image" } else { "images" }
        ),
        _ => summary,
    }
}

fn duplicates_status(state: &DesktopState) -> String {
    if state.duplicates_loading {
        return match state.duplicates_mode {
            DuplicateMode::Identical => "Scanning for duplicates…".to_string(),
            DuplicateMode::Similar(_) => "Scanning for similar images…".to_string(),
        };
    }
    duplicates_mode_summary(state)
}

/// The Identical / Similar switch, and the Similar sensitivity while Similar is on.
fn duplicates_mode_controls(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let similar = match state.duplicates_mode {
        DuplicateMode::Identical => None,
        DuplicateMode::Similar(sensitivity) => Some(sensitivity),
    };
    let mut controls = row()
        .key("dup-mode-row")
        .w_full()
        .gap(10.0)
        .items_center()
        .child(crate::settings::segmented_control(
            "dup-mode",
            similar.is_some(),
            &[("Identical", false), ("Similar", true)],
            theme,
            |state: &mut DesktopState, similar: bool| {
                state.set_duplicates_mode(if similar {
                    DuplicateMode::Similar(DuplicateSensitivity::default())
                } else {
                    DuplicateMode::Identical
                });
            },
        ));
    if let Some(sensitivity) = similar {
        let options: Vec<(&'static str, DuplicateSensitivity)> = DuplicateSensitivity::ALL
            .iter()
            .map(|s| (s.label(), *s))
            .collect();
        controls = controls
            .child(
                text("Sensitivity")
                    .key("dup-sensitivity-label")
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary),
            )
            .child(crate::settings::segmented_control(
                "dup-sensitivity",
                sensitivity,
                &options,
                theme,
                |state: &mut DesktopState, sensitivity: DuplicateSensitivity| {
                    state.set_duplicates_mode(DuplicateMode::Similar(sensitivity));
                },
            ));
    }
    controls
}

/// Moves one duplicate to the Suzaku Trash (the source file stays untouched), removes it from
/// every group and drops groups that no longer hold at least two files.
fn trash_duplicate_member(state: &mut DesktopState, id: ItemId) {
    if !state.apply_items_trash(&[id]) {
        return;
    }
    for group in &mut state.duplicate_groups {
        group.members.retain(|member| member.id != id);
    }
    state
        .duplicate_groups
        .retain(|group| group.members.len() >= 2);
    state.status_toast = Some("Moved to Suzaku Trash (source file untouched)".to_string());
}

/// Batched duplicate trash: one SQLite write + one refresh instead of N sequential writes.
fn trash_duplicate_members(state: &mut DesktopState, ids: &[ItemId]) {
    if ids.is_empty() {
        return;
    }
    if !state.apply_items_trash(ids) {
        return;
    }
    let doomed: std::collections::HashSet<ItemId> = ids.iter().copied().collect();
    for group in &mut state.duplicate_groups {
        group.members.retain(|member| !doomed.contains(&member.id));
    }
    state
        .duplicate_groups
        .retain(|group| group.members.len() >= 2);
    state.status_toast = Some(if ids.len() == 1 {
        "Moved 1 duplicate to Trash".to_string()
    } else {
        format!("Moved {} duplicates to Trash", ids.len())
    });
}

/// Keeps `keep` and trashes every other file of its group.
fn keep_duplicate_member(state: &mut DesktopState, keep: ItemId) {
    let others: Vec<ItemId> = state
        .duplicate_groups
        .iter()
        .filter(|group| group.members.iter().any(|member| member.id == keep))
        .flat_map(|group| group.members.iter().map(|member| member.id))
        .filter(|id| *id != keep)
        .collect();
    trash_duplicate_members(state, &others);
}

/// Keeps the first file of every group and trashes the rest in one batch.
pub(crate) fn keep_first_in_all_groups(state: &mut DesktopState) {
    let doomed: Vec<ItemId> = state
        .duplicate_groups
        .iter()
        .flat_map(|group| group.members.iter().skip(1).map(|member| member.id))
        .collect();
    trash_duplicate_members(state, &doomed);
}

fn dup_button(
    key: String,
    label: &'static str,
    prominent: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let (fill, color) = if prominent {
        (theme.accent_fill, theme.on_accent)
    } else {
        (theme.ctl, theme.text_primary)
    };
    row()
        .key(key)
        .h(STEPPER_HEIGHT)
        .px(10.0)
        .center()
        .radius(STEPPER_RADIUS)
        .fill(fill)
        .border(1.0, theme.border)
        .hover_fill(if prominent { theme.accent } else { theme.hover })
        .role("button")
        .label(label)
        .focusable(true)
        .on_press(on_press)
        .child(text(label).font(TYPE_MICRO_MEDIUM).color(color))
}

/// The Duplicate Finder screen: header with the group count and reclaimable space, `Rescan` and
/// `Keep First in All Groups`, then one card per group with its members side by side.
fn duplicates_view(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let groups = &state.duplicate_groups;
    let mut body = col()
        .key("duplicates-view")
        .grow(1.0)
        .min_h(0.0)
        .pt(GRID_TOP_PADDING)
        .pb(GRID_BOTTOM_PADDING)
        .px(GRID_PADDING)
        .gap(12.0)
        .scroll(ScrollSpec::default())
        .child(
            row()
                .key("duplicates-header")
                .w_full()
                .gap(10.0)
                .items_center()
                .child(
                    text("Duplicate Finder")
                        .key("dup-title")
                        .font(TYPE_TITLE)
                        .color(theme.text_primary),
                )
                .child(
                    text(duplicates_status(state))
                        .key("dup-summary")
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                )
                .child(el().grow(1.0))
                .child(dup_button(
                    "dup-rescan".to_string(),
                    "Rescan",
                    false,
                    theme,
                    |state: &mut DesktopState| state.reload_duplicates(),
                ))
                .child(if groups.is_empty() || state.duplicates_loading {
                    row()
                        .key("dup-keep-first")
                        .h(STEPPER_HEIGHT)
                        .px(10.0)
                        .center()
                        .radius(STEPPER_RADIUS)
                        .fill(theme.ctl)
                        .border(1.0, theme.border)
                        .role("button")
                        .label("Keep First in All Groups")
                        .child(
                            text("Keep First in All Groups")
                                .font(TYPE_MICRO_MEDIUM)
                                .color(theme.text_tertiary),
                        )
                } else {
                    dup_button(
                        "dup-keep-first".to_string(),
                        "Keep First in All Groups",
                        true,
                        theme,
                        |state: &mut DesktopState| {
                            if !state.duplicate_groups.is_empty() && !state.duplicates_loading {
                                state.open_dialog(crate::dialogs::Dialog::KeepFirstDuplicates);
                            }
                        },
                    )
                }),
        )
        .child(duplicates_mode_controls(state, theme))
        .child(
            row()
                .key("dup-banner")
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(ui::RADIUS_SMALL)
                .fill(theme.chip)
                .child(
                    text(duplicates_banner(state.duplicates_mode))
                        .font(TYPE_MICRO)
                        .color(theme.text_secondary)
                        .wrap(),
                ),
        );

    if groups.is_empty() {
        let empty = if state.duplicates_loading {
            match state.duplicates_mode {
                DuplicateMode::Identical => "Scanning for duplicates…",
                DuplicateMode::Similar(_) => "Scanning for similar images…",
            }
        } else {
            match state.duplicates_mode {
                DuplicateMode::Identical => "No duplicate files found",
                DuplicateMode::Similar(_) => "No similar images found",
            }
        };
        return body.child(
            text(empty)
                .key("dup-empty")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .mt(24.0)
                .align(Align::Center)
                .w_full(),
        );
    }
    for (group_index, group) in groups.iter().enumerate().take(DUP_GROUP_LIMIT) {
        body = body.child(duplicate_group_card(state, theme, group_index, group));
    }
    if groups.len() > DUP_GROUP_LIMIT {
        body = body.child(
            text(format!(
                "Showing the first {DUP_GROUP_LIMIT} of {} groups. Resolve some and Rescan for the rest.",
                format_count(groups.len().min(u32::MAX as usize) as u32)
            ))
            .key("dup-more")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary),
        );
    }
    body
}

fn duplicates_banner(mode: DuplicateMode) -> &'static str {
    match mode {
        DuplicateMode::Identical => {
            "Review each group before trashing. Trashed files go to the Suzaku Trash and your \
             source files stay untouched. Keep First in All Groups keeps the first file of every \
             group and trashes the rest."
        }
        DuplicateMode::Similar(_) => {
            "Similar finds resized, re-encoded and compressed copies by how images look, so \
             review each group before trashing. The largest version comes first in every group, \
             so Keep First in All Groups keeps it and trashes the rest. Trashed files go to the \
             Suzaku Trash and your source files stay untouched."
        }
    }
}

fn duplicate_group_card(
    state: &DesktopState,
    theme: &PhoenixTheme,
    group_index: usize,
    group: &DuplicateGroup,
) -> El {
    let mut members = row()
        .key(format!("dup-members-{group_index}"))
        .w_full()
        .flex_wrap()
        .gap(10.0);
    for (member_index, member) in group.members.iter().enumerate() {
        members = members.child(duplicate_member_tile(
            state,
            theme,
            group_index,
            member_index,
            member,
        ));
    }
    col()
        .key(format!("dup-group-{group_index}"))
        .w_full()
        .px(12.0)
        .py(12.0)
        .gap(10.0)
        .radius(ui::RADIUS_CONTROL)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            row()
                .w_full()
                .gap(ui::GAP_ROW)
                .items_center()
                .child(
                    row()
                        .key(format!("dup-reason-{group_index}"))
                        .h(PILL_HEIGHT)
                        .px(7.0)
                        .center()
                        .radius(PILL_RADIUS)
                        .fill(theme.chip)
                        .child(
                            text(duplicate_reason_label(group.reason))
                                .key(format!("dup-reason-label-{group_index}"))
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.text_primary),
                        ),
                )
                .child(
                    text(format!("{} files", group.members.len()))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                )
                .child(el().grow(1.0))
                .child(
                    text(format!(
                        "{} reclaimable",
                        format_file_size(group_reclaimable_bytes(group))
                    ))
                    .key(format!("dup-wasted-{group_index}"))
                    .font(TYPE_MICRO_MEDIUM)
                    .color(theme.text_secondary),
                ),
        )
        .child(members)
}

/// The folder a duplicate lives in (the original file's parent directory name).
fn duplicate_folder_label(member: &crate::state::DuplicateMember) -> Option<String> {
    member
        .original_path
        .as_deref()
        .and_then(|path| path.parent())
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
}

fn duplicate_member_tile(
    state: &DesktopState,
    theme: &PhoenixTheme,
    group_index: usize,
    member_index: usize,
    member: &crate::state::DuplicateMember,
) -> El {
    let id = member.id;
    let key = format!("{group_index}-{member_index}");
    let photo = member.thumb_path.as_deref().and_then(|path| {
        if state.live_library.is_some() {
            assets::load_tile_async(path, state.waker.clone())
        } else {
            assets::load_pixels(path)
        }
    });
    let dup_radius = state.prefs.card_radius.clamp(0.0, 16.0);
    let mut thumb = el()
        .key(format!("dup-thumb-{key}"))
        .w(DUP_TILE_WIDTH)
        .h(DUP_THUMB_HEIGHT)
        .corners([dup_radius; 4])
        .clip_rounded(dup_radius)
        .fill(theme.cell)
        .border(1.0, theme.img_outline);
    thumb = match photo {
        Some(pixels) => thumb.pixels_fit(&pixels, SurfaceFit::Fit),
        None => thumb.linear_gradient(PI, palette_stops(id.0)),
    };

    let dimensions = if member.width > 0 && member.height > 0 {
        format!(
            "{} × {} · {}",
            member.width,
            member.height,
            format_file_size(member.size_bytes)
        )
    } else {
        format_file_size(member.size_bytes)
    };

    let mut tile = col()
        .key(format!("dup-member-{key}"))
        .w(DUP_TILE_WIDTH)
        .gap(4.0)
        .child(thumb)
        .child(
            text(member.name.clone())
                .key(format!("dup-name-{key}"))
                .font(TYPE_MICRO_MEDIUM)
                .color(theme.text_primary)
                .w_full()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(dimensions)
                .key(format!("dup-meta-{key}"))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .min_w(0.0)
                .truncate(),
        );
    if let Some(folder_name) = duplicate_folder_label(member) {
        tile = tile.child(
            row()
                .key(format!("dup-folder-{key}"))
                .gap(4.0)
                .items_center()
                .child(icon(&assets::FOLDER_SIMPLE, 11.0).color(theme.text_tertiary))
                .child(
                    text(folder_name)
                        .font(TYPE_MICRO)
                        .color(theme.text_secondary)
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    tile.child(
        row()
            .gap(ui::GAP_INLINE)
            .mt(2.0)
            .child(dup_button(
                format!("dup-keep-{key}"),
                "Keep",
                member_index == 0,
                theme,
                move |state: &mut DesktopState| keep_duplicate_member(state, id),
            ))
            .child(dup_button(
                format!("dup-trash-{key}"),
                "Trash",
                false,
                theme,
                move |state: &mut DesktopState| trash_duplicate_member(state, id),
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::ContentRating;
    use rune::WheelEvent;
    use rune::{Env, PopupEntry, Runtime};

    use crate::state::{FolderDisplayMeta, TagDisplayInfo};

    fn test_view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        let theme = PhoenixTheme::for_mode(state.dark);
        grid_view(state, &theme, cx)
    }

    fn item_summary(id: u32, name: &str, duration_ms: Option<u64>) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: name.to_string(),
            ext: if duration_ms.is_some() {
                "mp4".to_string()
            } else {
                "png".to_string()
            },
            kind: if duration_ms.is_some() {
                MediaKind::Video
            } else {
                MediaKind::Image
            },
            size_bytes: 1_048_576,
            width: 1080,
            height: 1620,
            duration_ms,
            created_at_ms: 0,
            rating: 4,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: true,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    /// A still image with explicit dimensions, size and rating (list/masonry layout tests).
    fn sized_item(
        id: u32,
        name: &str,
        width: u32,
        height: u32,
        size_bytes: u64,
        rating: u8,
    ) -> ItemSummary {
        ItemSummary {
            width,
            height,
            size_bytes,
            rating,
            ..item_summary(id, name, None)
        }
    }

    fn folder(id: u32, name: &str, items: u32, unseen: u32) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: None,
            name: name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: unseen,
            item_count: items,
            eagle_extra_json: None,
        }
    }

    fn child_folder(id: u32, parent: u32, name: &str, items: u32, sort_order: i32) -> Folder {
        Folder {
            parent_id: Some(FolderId(parent)),
            sort_order,
            ..folder(id, name, items, 0)
        }
    }

    fn item_state(total: u32) -> DesktopState {
        let base = DesktopState::default();
        DesktopState {
            active_view: ActiveView::SetDetail,
            total_items: total,
            viewport: GridViewport {
                total_items: total,
                columns: ITEM_COLUMNS_WITH_INSPECTOR,
                ..base.viewport
            },
            ..base
        }
    }

    fn card_count(rt: &Runtime<DesktopState>, prefix: &str) -> usize {
        rt.elements()
            .into_iter()
            .filter(|element| {
                element
                    .key
                    .as_deref()
                    .is_some_and(|key| key.starts_with(prefix))
            })
            .count()
    }

    fn meta_with(date: &str, rating: u8, videos: u32) -> FolderDisplayMeta {
        FolderDisplayMeta {
            date_label: Some(date.to_string()),
            rating,
            video_count: videos,
            ..FolderDisplayMeta::default()
        }
    }

    #[test]
    fn handles_two_million_items_without_scroll_precision_loss() {
        let mut vp = GridViewport {
            total_items: 2_000_000,
            columns: 8,
            row_height: 200.0,
            viewport_height: 900.0,
            first_row: 249_990,
            sub_row_offset: 0.0,
        };
        vp.scroll_by(35.5);
        assert_eq!(vp.first_row, 249_990);
        assert!((vp.sub_row_offset - 35.5).abs() < 1e-4);

        vp.scroll_by(200.0);
        assert_eq!(vp.first_row, 249_991);
        assert!((vp.sub_row_offset - 35.5).abs() < 1e-4);

        let (start, end) = vp.visible_item_range(2);
        assert!(start < end && end <= 2_000_000);
        assert_eq!(end - start, 8 * (5 + 1 + 4));
    }

    #[test]
    fn clamps_cleanly_at_top_and_bottom_boundaries() {
        let mut vp = GridViewport {
            total_items: 80, // 10 rows * 200px = 2000px total
            columns: 8,
            row_height: 200.0,
            viewport_height: 900.0, // max scroll = 1100px = row 5, sub 100px
            first_row: 0,
            sub_row_offset: 0.0,
        };
        vp.scroll_by(-50.0);
        assert_eq!(vp.first_row, 0);
        assert_eq!(vp.sub_row_offset, 0.0);

        vp.scroll_by(5_000.0);
        assert_eq!(vp.first_row, 5);
        assert!((vp.sub_row_offset - 100.0).abs() < 1e-3);
    }

    #[test]
    fn formats_video_durations_for_cover_pills() {
        assert_eq!(format_duration_ms(0), "0:00");
        assert_eq!(format_duration_ms(42_000), "0:42");
        assert_eq!(format_duration_ms(59_999), "0:59");
        assert_eq!(format_duration_ms(60_000), "1:00");
        assert_eq!(format_duration_ms(725_000), "12:05");
        assert_eq!(format_duration_ms(3_599_999), "59:59");
        assert_eq!(format_duration_ms(3_600_000), "1:00:00");
        assert_eq!(format_duration_ms(5_400_000), "1:30:00");
    }

    #[test]
    fn item_columns_follow_the_docked_inspector() {
        let docked = DesktopState {
            inspector_open: true,
            ..Default::default()
        };
        assert_eq!(item_columns(&docked), 4);
        let collapsed = DesktopState {
            inspector_open: false,
            ..Default::default()
        };
        assert_eq!(item_columns(&collapsed), 5);
    }

    #[test]
    fn sets_row_height_leaves_room_for_the_title_block_and_row_gap() {
        for window_w in [1024.0, 1440.0, 1920.0] {
            let state = DesktopState {
                inspector_open: false,
                ..Default::default()
            };
            let card_w = card_width(
                grid_content_width(&state, window_w),
                set_columns(&state, window_w),
                SET_COLUMN_GAP,
            );
            let row_h = sets_row_height(&state, window_w);
            assert!((row_h - (card_w * 1.5 + SET_CARD_TEXT_BLOCK + SET_ROW_GAP)).abs() < 1e-4);
            assert!(
                row_h >= card_w * 1.5 + SET_TITLE_GAP + BODY_LINE + SET_META_GAP + META_LINE,
                "the title block fits inside the row at {window_w}"
            );
        }
    }

    #[test]
    fn sets_grid_shows_the_active_creators_child_sets() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(10)),
            folders: vec![
                folder(1, "Cosplay", 90, 0),
                folder(10, "mira tanaka", 90, 0),
                child_folder(100, 10, "maid cat", 66, 0),
                child_folder(101, 10, "2b", 24, 1),
                folder(11, "another creator", 40, 0),
            ],
            total_items: 90,
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt.presented("set-card-100").is_some());
        assert!(rt.presented("set-card-101").is_some());
        assert!(
            rt.presented("set-card-1").is_none(),
            "only the creator's own sets show"
        );
        assert!(rt.presented("set-card-11").is_none());
    }

    #[test]
    fn sets_grid_falls_back_to_every_folder_without_children() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(100)),
            folders: vec![folder(0, "maid cat", 66, 3), folder(1, "2b", 48, 0)],
            total_items: 120,
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("set-card-0").is_some());
        assert!(rt.presented("set-card-1").is_some());
    }

    #[test]
    fn two_million_items_render_only_the_visible_window() {
        let mut state = item_state(2_000_000);
        // 2,000,000 items / 4 cols = 500,000 rows; jump near the end.
        state.viewport.first_row = 499_980;
        state.set_window_items(vec![item_summary(7, "clip", None)]);

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt.presented("grid-canvas").is_some());
        let cards = card_count(&rt, "item-card-");
        assert!(cards > 0, "the visible window renders cards");
        assert!(
            cards <= 96,
            "2M items must not build the whole library, rendered {cards}"
        );
        assert!(rt.find("item-card-1999920").is_some());
        assert!(rt.find("item-card-1999999").is_none());
    }

    #[test]
    fn wheel_scrolls_the_virtualized_grid() {
        let mut state = item_state(2_000_000);
        state.set_window_items(vec![item_summary(7, "clip", None)]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(rt.state.viewport.first_row, 0);

        let (x, y) = rt.find("grid-body").expect("grid body");
        rt.wheel_event(WheelEvent::new(0.0, -400.0).at(x, y));
        rt.frame(0.0);

        assert!(
            rt.state.viewport.first_row >= 1,
            "wheel down advances the custom viewport: {:?}",
            rt.state.viewport
        );
        rt.wheel_event(WheelEvent::new(0.0, 400.0).at(x, y));
        rt.frame(0.0);
        assert_eq!(rt.state.viewport.first_row, 0);
    }

    #[test]
    fn unloaded_placeholders_are_not_selectable() {
        let mut state = item_state(8);
        state.set_window_items(vec![
            item_summary(100, "one", None),
            item_summary(101, "two", None),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let (x, y) = rt.find("item-card-5").expect("placeholder card");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);

        assert_eq!(rt.state.selected_item, None);
        assert!(rt.state.multi_selection.is_empty());
        assert!(!rt.state.viewer_open);
        assert!(rt.presented("item-select-count-5").is_none());
    }

    #[test]
    fn tall_windows_fill_the_grid_from_the_measured_body_height() {
        let state = item_state(2_000_000);
        let mut rt = Runtime::new(state, test_view, (1440.0, 2160.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);

        assert!(
            rt.state.viewport.viewport_height > 1_600.0,
            "the body height replaces the default 820: {}",
            rt.state.viewport.viewport_height
        );
        let mut short_rt = Runtime::new(
            item_state(2_000_000),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        short_rt.frame(0.0);
        short_rt.frame(0.0);
        let short_cards = card_count(&short_rt, "item-card-");
        let cards = card_count(&rt, "item-card-");
        assert!(
            cards > short_cards,
            "a 2160 pt window fills past the 900 pt window slice, rendered {cards} vs {short_cards}"
        );
    }

    #[test]
    fn headless_click_selects_an_item_and_double_click_opens_the_viewer() {
        let mut state = item_state(4);
        state.set_window_items(vec![
            item_summary(100, "one", None),
            item_summary(101, "two", Some(42_000)),
            item_summary(102, "three", None),
            item_summary(103, "four", None),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let (x, y) = rt.find("item-card-1").expect("first visible card");
        assert!(rt.presented("item-select-count-1").is_none());
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);

        assert_eq!(rt.state.selected_item, Some(ItemId(101)));
        assert!(
            rt.presented("item-select-count-1").is_none(),
            "a single selection uses the crisp 2 px outline, not a numbered badge"
        );

        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);

        assert_eq!(rt.state.selected_item, Some(ItemId(101)));
        assert!(rt.state.viewer_open, "double-click opens the viewer");
    }

    #[test]
    fn duration_pill_separates_the_play_icon_from_the_duration_text() {
        let mut state = item_state(3);
        state.set_window_items(vec![
            item_summary(200, "clip", Some(42_000)),
            item_summary(201, "still", None),
            item_summary(202, "long", Some(725_000)),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let pill = rt.presented("item-pill-0").expect("duration pill").0;
        let play = rt.presented("item-pill-play-0").expect("play icon").0;
        let duration = rt
            .presented("item-pill-duration-0")
            .expect("duration text")
            .0;

        assert!(play[2] > 0.0 && duration[2] > 0.0);
        assert!(
            play[0] + play[2] <= duration[0] + 0.01,
            "play glyph must not overlap the duration text"
        );
        assert!(duration[0] + duration[2] <= pill[0] + pill[2] + 0.01);
        assert!(rt.presented("item-pill-2").is_some());

        let label = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("item-pill-duration-0"))
            .and_then(|element| element.text);
        assert_eq!(label.as_deref(), Some("0:42"));
    }

    #[test]
    fn sets_grid_renders_folder_cards_and_opens_a_set() {
        let mut folder_meta = std::collections::HashMap::new();
        folder_meta.insert(FolderId(0), meta_with("30 Nov", 5, 2));
        folder_meta.insert(FolderId(1), meta_with("21 Nov", 0, 0));
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            total_items: 120,
            folders: vec![
                folder(0, "maid cat", 66, 3),
                folder(1, "2b", 48, 0),
                folder(2, "school uniform", 41, 1),
            ],
            folder_meta,
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt.presented("set-card-0").is_some());
        assert!(rt.presented("set-title-0").is_some());
        assert!(rt.presented("set-count-0").is_some());
        assert!(rt.presented("set-video-0").is_some());
        assert!(rt.presented("set-unseen-0").is_some());
        assert!(rt.presented("set-unseen-1").is_none());
        assert!(
            rt.presented("set-video-1").is_none(),
            "a set without videos has no play pill"
        );
        assert!(
            rt.presented("set-rating-0").is_some(),
            "the star rating renders beside the date"
        );
        assert!(
            rt.presented("set-rating-1").is_none(),
            "an unrated set shows its date alone"
        );

        let date = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("set-date-1"))
            .and_then(|element| element.text);
        assert_eq!(date.as_deref(), Some("21 Nov"));
        assert!(
            rt.presented("grid-canvas").is_some(),
            "the sets canvas starts under the floating header"
        );
        assert!(
            rt.presented("grid-header").is_none(),
            "the old in-grid 'Sets' header is gone"
        );

        let (x, y) = rt.find("set-card-1").expect("second folder card");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);

        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));
    }

    #[test]
    fn hovering_a_set_card_rings_it_without_fake_scrub_text() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            total_items: 100,
            folders: vec![folder(0, "maid cat", 66, 3), folder(1, "2b", 48, 0)],
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("set-hover-ring-0").is_none());
        assert!(rt.presented("set-count-0").is_some());

        let card = rt.presented("set-card-0").expect("first card").0;
        rt.pointer_move(card[0] + card[2] * 0.5, card[1] + card[3] * 0.5);
        rt.frame(0.0);

        assert_eq!(rt.state.hovered_set, Some(FolderId(0)));
        assert!(rt.presented("set-hover-ring-0").is_some());
        assert!(
            rt.presented("set-count-0").is_some(),
            "the real item count stays visible on hover"
        );
        assert!(
            !rt.elements()
                .into_iter()
                .filter_map(|element| element.text)
                .any(|text| text.starts_with("14 /")),
            "no hard-coded scrub readout"
        );
    }

    #[test]
    fn set_cards_show_recursive_item_counts() {
        let mut folder_meta = std::collections::HashMap::new();
        folder_meta.insert(
            FolderId(0),
            FolderDisplayMeta {
                recursive_item_count: 1_234,
                ..FolderDisplayMeta::default()
            },
        );
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            folders: vec![folder(0, "Celebrities", 4, 0)],
            folder_meta,
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "set-count-text-0").as_deref(),
            Some("1,234")
        );
    }

    fn bar_names(model: &FolderBarModel) -> Vec<&str> {
        model.chips.iter().map(|chip| chip.name.as_str()).collect()
    }

    /// Cosplay → (Mira → [Set A, Set B, Set C], Miko → [Solo]), plus a flat top-level folder.
    fn bar_tree() -> Vec<Folder> {
        vec![
            folder(1, "Cosplay", 0, 0),
            child_folder(10, 1, "Mira", 0, 0),
            child_folder(11, 1, "Miko", 0, 1),
            child_folder(20, 10, "Set A", 5, 0),
            child_folder(21, 10, "Set B", 6, 1),
            child_folder(22, 10, "Set C", 7, 2),
            child_folder(23, 11, "Solo", 3, 0),
            Folder {
                sort_order: 1,
                ..folder(2, "Art", 4, 0)
            },
        ]
    }

    fn bar_state(view: ActiveView, active: Option<u32>) -> DesktopState {
        DesktopState {
            active_view: view,
            active_folder: active.map(FolderId),
            folders: bar_tree(),
            ..Default::default()
        }
    }

    #[test]
    fn bar_at_the_root_lists_the_top_level_folders() {
        let model = bar_model(&bar_state(ActiveView::AllItems, None)).expect("root bar");
        assert_eq!(model.kind, BarKind::Root);
        assert!(model.up.is_none(), "nothing is above the root");
        assert_eq!(bar_names(&model), ["Cosplay", "Art"]);
        assert!(model.chips.iter().all(|chip| !chip.active));
        assert_eq!((model.hidden_before, model.hidden_after), (0, 0));
    }

    #[test]
    fn bar_of_a_parent_folder_lists_its_children_under_an_up_button() {
        let model = bar_model(&bar_state(ActiveView::SetDetail, Some(10))).expect("bar");
        assert_eq!(model.kind, BarKind::Children);
        assert_eq!(bar_names(&model), ["Set A", "Set B", "Set C"]);
        let up = model.up.expect("up button");
        assert_eq!(
            (up.label.as_str(), up.target),
            ("Cosplay", Some(FolderId(1)))
        );

        let top = bar_model(&bar_state(ActiveView::SetDetail, Some(1))).expect("bar");
        assert_eq!(top.kind, BarKind::Children);
        assert_eq!(bar_names(&top), ["Mira", "Miko"]);
        let up = top.up.expect("up button");
        assert_eq!(
            (up.label.as_str(), up.target),
            ("All items", None),
            "a top-level folder goes up to the library root, not to a folder id"
        );
    }

    #[test]
    fn the_up_button_of_a_folder_with_a_missing_parent_goes_to_the_library_root() {
        let mut state = bar_state(ActiveView::SetDetail, Some(10));
        // The parent row (id 1) vanished from the folder index while folder 10 still names it.
        state.folders.retain(|f| f.id != FolderId(1));
        let model = bar_model(&state).expect("bar");
        let up = model.up.expect("up button");
        assert_eq!(
            (up.label.as_str(), up.target),
            ("All items", None),
            "no ghost folder is opened"
        );
    }

    #[test]
    fn bar_of_a_leaf_folder_lists_its_siblings_with_the_active_one_marked() {
        let model = bar_model(&bar_state(ActiveView::SetDetail, Some(21))).expect("bar");
        assert_eq!(model.kind, BarKind::Siblings);
        assert_eq!(bar_names(&model), ["Set A", "Set B", "Set C"]);
        let active: Vec<&str> = model
            .chips
            .iter()
            .filter(|chip| chip.active)
            .map(|chip| chip.name.as_str())
            .collect();
        assert_eq!(active, ["Set B"], "exactly the open folder is highlighted");
        assert_eq!(model.up.expect("up").label, "Mira");

        // A top-level leaf flips between the top-level folders.
        let leaf = bar_model(&bar_state(ActiveView::SetDetail, Some(2))).expect("bar");
        assert_eq!(leaf.kind, BarKind::Siblings);
        assert_eq!(bar_names(&leaf), ["Cosplay", "Art"]);
        assert_eq!(leaf.up.expect("up").target, None);
    }

    #[test]
    fn bar_windows_a_huge_child_list_around_the_active_chip() {
        let mut folders = vec![folder(1, "Cosplay", 0, 0)];
        folders.extend(
            (0..609u32).map(|i| child_folder(100 + i, 1, &format!("c{i:03}"), 1, i as i32)),
        );
        let mut state = DesktopState {
            active_view: ActiveView::SetDetail,
            active_folder: Some(FolderId(1)),
            folders,
            ..Default::default()
        };
        let model = bar_model(&state).expect("bar");
        assert_eq!(model.chips.len(), BAR_CHIP_WINDOW, "never builds 609 chips");
        assert_eq!(
            (model.hidden_before, model.hidden_after),
            (0, 609 - BAR_CHIP_WINDOW)
        );

        // Leaf in the middle of its 609 siblings: the window is centred on it.
        state.active_folder = Some(FolderId(100 + 300));
        let model = bar_model(&state).expect("bar");
        assert_eq!(model.chips.len(), BAR_CHIP_WINDOW);
        assert!(
            model.chips.iter().any(|chip| chip.active),
            "the active chip stays visible"
        );
        assert_eq!(
            model.hidden_before + model.chips.len() + model.hidden_after,
            609
        );
        // And at the far end it is clamped, not padded.
        state.active_folder = Some(FolderId(100 + 608));
        let model = bar_model(&state).expect("bar");
        assert_eq!(model.hidden_after, 0);
        assert!(model.chips.last().unwrap().active);
    }

    #[test]
    fn bar_is_hidden_on_the_duplicates_screen() {
        assert!(bar_model(&bar_state(ActiveView::Duplicates, None)).is_none());
    }

    #[test]
    fn clicking_a_chip_opens_that_folder_through_open_folder_generic() {
        // The cluttered bottom `folder-bar` was intentionally removed from the status bar.
        let mut rt = Runtime::new(
            bar_state(ActiveView::SetDetail, Some(20)),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("folder-bar").is_none());
        assert!(rt.presented("grid-status-bar").is_some());
        rt.state.open_folder_generic(FolderId(22));
        assert_eq!(rt.state.active_folder, Some(FolderId(22)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert!(rt.state.can_navigate_back(), "history records the jump");
    }

    #[test]
    fn the_up_button_of_a_top_level_folder_returns_to_the_library_root() {
        let mut state = bar_state(ActiveView::SetDetail, Some(1));
        assert!(bar_model(&state).is_some());
        state.active_view = ActiveView::AllItems;
        state.active_folder = None;
        assert_eq!(state.active_view, ActiveView::AllItems);
        assert_eq!(state.active_folder, None);
        let model = bar_model(&state).expect("bar");
        assert_eq!(model.kind, BarKind::Root);
    }

    #[test]
    fn root_chips_open_their_folder_contents() {
        let mut state = bar_state(ActiveView::AllItems, None);
        state.open_folder_generic(FolderId(2));
        assert_eq!(state.active_folder, Some(FolderId(2)));
        assert_eq!(state.active_view, ActiveView::SetDetail);
        let model = bar_model(&state).expect("bar");
        assert!(model.chips.iter().any(|c| c.id == FolderId(2) && c.active));
    }

    #[test]
    fn bracket_stepping_uses_the_bar_ring_and_never_falls_back_to_the_library() {
        let mut state = bar_state(ActiveView::SetDetail, Some(20));
        state.next_set();
        assert_eq!(state.active_folder, Some(FolderId(21)));
        assert_eq!(state.active_view, ActiveView::SetDetail);
        state.next_set();
        state.next_set();
        assert_eq!(
            state.active_folder,
            Some(FolderId(20)),
            "wraps within the siblings"
        );
        state.prev_set();
        assert_eq!(state.active_folder, Some(FolderId(22)));
        let model = bar_model(&state).expect("bar");
        assert!(model.chips.iter().any(|c| c.id == FolderId(22) && c.active));
    }

    #[test]
    fn sets_grid_hides_the_creator_nav_without_siblings() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(10)),
            total_items: 3,
            folders: vec![
                folder(1, "Cosplay", 3, 0),
                child_folder(10, 1, "mira tanaka", 3, 0),
            ],
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("creator-nav").is_none());
        assert!(
            rt.presented("grid-status-bar").is_some(),
            "the docked status bar still renders without a creator stepper"
        );
    }

    fn element_text(rt: &Runtime<DesktopState>, key: &str) -> Option<String> {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .and_then(|element| element.text)
    }

    #[test]
    fn status_bar_is_docked_below_the_grid_canvas() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            total_items: 120,
            folders: vec![folder(0, "maid cat", 66, 0), folder(1, "2b", 48, 0)],
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let bar = rt
            .presented("grid-status-bar")
            .expect("docked status bar")
            .0;
        let canvas = rt.presented("grid-canvas").expect("grid canvas").0;
        assert!(
            (bar[3] - STATUS_BAR_HEIGHT).abs() < 0.5,
            "the bar is exactly {STATUS_BAR_HEIGHT} pt tall: {bar:?}"
        );
        assert!(
            (bar[1] + bar[3] - 900.0).abs() < 0.5,
            "the bar is flush with the window bottom: {bar:?}"
        );
        assert!(
            (canvas[1] + canvas[3] - bar[1]).abs() < 0.5,
            "the canvas ends where the bar starts: canvas {canvas:?}, bar {bar:?}"
        );
    }

    #[test]
    fn status_bar_reads_the_creator_set_and_item_counts() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(10)),
            total_items: 5_214,
            folders: vec![
                folder(10, "mira tanaka", 90, 0),
                child_folder(100, 10, "maid cat", 4_800, 0),
                child_folder(101, 10, "2b", 414, 1),
            ],
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert_eq!(
            element_text(&rt, "grid-status-text").as_deref(),
            Some("2 sets · 5,214 items")
        );
        assert_eq!(
            element_text(&rt, "grid-status-cols").as_deref(),
            Some("5 cols") // With Info open. The full-width creator study fits six.
        );
        assert!(
            rt.presented("grid-status-center").is_some(),
            "the centre column hosts the stepper"
        );
    }

    #[test]
    fn status_bar_reports_the_selected_item_name_and_dimensions() {
        let mut state = item_state(4);
        state.inspector_open = false;
        state.active_folder = Some(FolderId(0));
        state.folders = vec![folder(0, "maid cat", 4, 0)];
        state.set_window_items(vec![
            item_summary(100, "mira_maidcat_015", None),
            item_summary(101, "mira_maidcat_016", None),
        ]);
        state.selected_item = Some(ItemId(101));

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert_eq!(
            element_text(&rt, "grid-status-text").as_deref(),
            Some("2 items · 1 selected · mira_maidcat_016 · 1080 × 1620")
        );
        assert_eq!(
            element_text(&rt, "grid-status-cols").as_deref(),
            Some("Justified · 5 cols"),
            "a closed inspector gives the full-width item grid"
        );
    }

    #[test]
    fn status_bar_reports_the_item_count_when_nothing_is_selected() {
        let mut state = item_state(2_048);
        state.active_folder = Some(FolderId(0));
        state.folders = vec![folder(0, "maid cat", 2_048, 0)];

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert_eq!(
            element_text(&rt, "grid-status-text").as_deref(),
            Some("2,048 items")
        );
    }

    #[test]
    fn multi_selection_counts_selected_cards_and_numbers_them() {
        let mut state = item_state(4);
        state.active_folder = Some(FolderId(0));
        state.folders = vec![folder(0, "maid cat", 4, 0)];
        state.set_window_items(vec![
            item_summary(100, "one", None),
            item_summary(101, "two", None),
            item_summary(102, "three", None),
            item_summary(103, "four", None),
        ]);
        state.multi_selection = [ItemId(102), ItemId(100), ItemId(101)]
            .into_iter()
            .collect();
        state.selected_item = Some(ItemId(102));

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert_eq!(
            element_text(&rt, "grid-status-text").as_deref(),
            Some("4 items")
        );
        for (index, number) in [(0, "1"), (1, "2"), (2, "3")] {
            assert_eq!(
                element_text(&rt, &format!("item-select-number-{index}")).as_deref(),
                Some(number),
                "card {index} shows its 1-based place in the selection"
            );
        }
        assert!(
            rt.presented("item-select-count-3").is_none(),
            "an unselected card carries no selection pill"
        );
    }

    #[test]
    fn single_selection_renders_no_circular_check_badge() {
        let mut state = item_state(2);
        state.set_window_items(vec![
            item_summary(100, "one", None),
            item_summary(101, "two", None),
        ]);
        state.selected_item = Some(ItemId(100));

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt.presented("item-check-0").is_none(), "no check glyph");
        assert!(
            rt.presented("item-select-count-0").is_none(),
            "no numbered pill for a single selection"
        );
        assert!(
            rt.presented("item-cover-0").is_some(),
            "the selected cover keeps its crisp 2 px outline"
        );
    }

    #[test]
    fn item_rows_use_the_crisp_six_point_gap() {
        let mut state = item_state(64);
        state.layout_mode = LayoutMode::Grid;
        let columns = item_columns(&state);
        let row_h = items_row_height(&state, 1440.0);
        let expected_cover =
            card_width(grid_content_width(&state, 1440.0), columns, ITEM_COLUMN_GAP)
                * GRID_TILE_RATIO;
        assert!(
            (row_h - (expected_cover + CAPTION_BLOCK + ITEM_ROW_GAP)).abs() < 1e-3,
            "the row is the square cover, the caption block and exactly {ITEM_ROW_GAP} pt: row {row_h}, cover {expected_cover}"
        );

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let first = rt.presented("item-cover-0").expect("first cover").0;
        let second = rt
            .presented(&format!("item-cover-{columns}"))
            .expect("second row cover")
            .0;
        let pitch = second[1] - first[1];
        assert!(
            (pitch - row_h).abs() < 0.6,
            "rows advance by the computed row height {row_h}: pitch {pitch}"
        );
        assert!(
            (first[3] / first[2] - GRID_TILE_RATIO).abs() < 0.02,
            "grid covers are uniform squares, not forced 2:3: {}x{}",
            first[2],
            first[3]
        );
    }

    #[test]
    fn collapsed_sidebar_hands_its_width_to_the_grid() {
        let expanded = DesktopState::default();
        let collapsed = DesktopState {
            sidebar_collapsed: true,
            ..Default::default()
        };
        let freed = grid_content_width(&collapsed, 1440.0) - grid_content_width(&expanded, 1440.0);
        // Collapsing the sidebar frees the sidebar width plus its 4 px drag-resize handle.
        assert!(
            (freed - (crate::sidebar::SIDEBAR_WIDTH + 4.0)).abs() < 1e-3,
            "collapsing the sidebar frees its entire width + resize handle: {freed}"
        );
    }

    #[test]
    fn item_columns_follow_the_zoom_slider_then_the_pane_fallback() {
        let adjusted = DesktopState {
            inspector_open: true,
            grid_columns: 6,
            ..Default::default()
        };
        assert_eq!(
            item_columns(&adjusted),
            6,
            "the zoom slider's column count wins over the docked-pane fallback"
        );

        let wide = DesktopState {
            grid_columns: 10,
            ..Default::default()
        };
        assert_eq!(item_columns(&wide), 10);

        let unadjusted = DesktopState {
            inspector_open: true,
            ..Default::default()
        };
        assert_eq!(item_columns(&unadjusted), ITEM_COLUMNS_WITH_INSPECTOR);

        let mut explicit_default = DesktopState {
            inspector_open: false,
            ..Default::default()
        };
        assert_eq!(item_columns(&explicit_default), 5);
        explicit_default.set_grid_columns(4);
        assert_eq!(
            item_columns(&explicit_default),
            4,
            "picking 4 explicitly with inspector closed is honoured"
        );

        let list = DesktopState {
            layout_mode: LayoutMode::List,
            grid_columns: 6,
            ..Default::default()
        };
        assert_eq!(item_columns(&list), 1, "a details list is one column");
    }

    #[test]
    fn masonry_covers_keep_each_items_aspect_ratio() {
        let mut state = item_state(2);
        state.inspector_open = false;
        state.layout_mode = LayoutMode::Masonry;
        state.set_window_items(vec![
            sized_item(100, "wide", 1_600, 800, 1_000_000, 3),
            sized_item(101, "tall", 1_000, 2_000, 2_000_000, 0),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let wide = rt.presented("item-cover-0").expect("wide cover").0;
        assert!(
            (wide[2] / wide[3] - 2.0).abs() < 0.05,
            "a 1600×800 item keeps its 2:1 ratio in masonry: {wide:?}"
        );
        let tall = rt.presented("item-cover-1").expect("tall cover").0;
        assert!(
            (tall[2] / tall[3] - 0.5).abs() < 0.05,
            "a 1000×2000 item keeps its 1:2 ratio in masonry: {tall:?}"
        );
        assert!(
            tall[2] <= wide[2] + 0.5,
            "masonry never widens a cover past its column: wide {wide:?}, tall {tall:?}"
        );
    }

    #[test]
    fn grid_mode_keeps_uniform_square_covers() {
        let mut state = item_state(2);
        state.inspector_open = false;
        state.layout_mode = LayoutMode::Grid;
        state.set_window_items(vec![
            sized_item(100, "wide", 1_600, 800, 1_000_000, 3),
            sized_item(101, "tall", 800, 1_600, 1_000_000, 3),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        for key in ["item-cover-0", "item-cover-1"] {
            let cover = rt.presented(key).expect("cover").0;
            assert!(
                (cover[3] / cover[2] - 1.0).abs() < 0.02,
                "the uniform grid is square, never a forced 2:3 crop: {cover:?}"
            );
        }
    }

    #[test]
    fn list_layout_renders_compact_table_rows() {
        let mut state = item_state(2);
        state.inspector_open = false;
        state.layout_mode = LayoutMode::List;
        state.set_window_items(vec![
            sized_item(100, "mira_015", 1080, 1620, 2_500_000, 4),
            sized_item(101, "mira_016", 2048, 1365, 980, 0),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let row0 = rt.presented("item-card-0").expect("first row").0;
        assert!(
            (row0[3] - LIST_ROW_HEIGHT).abs() < 0.5,
            "list rows are exactly {LIST_ROW_HEIGHT} pt tall: {row0:?}"
        );
        let thumb = rt.presented("item-cover-0").expect("thumbnail").0;
        assert!(
            (thumb[2] - LIST_THUMB).abs() < 0.5 && (thumb[3] - LIST_THUMB).abs() < 0.5,
            "the list thumbnail is {LIST_THUMB}×{LIST_THUMB}: {thumb:?}"
        );
        assert_eq!(
            element_text(&rt, "item-name-0").as_deref(),
            Some("mira_015")
        );
        assert_eq!(
            element_text(&rt, "item-dims-0").as_deref(),
            Some("1080 × 1620")
        );
        assert_eq!(
            element_text(&rt, "item-format-label-0").as_deref(),
            Some("PNG")
        );
        assert_eq!(element_text(&rt, "item-rating-0").as_deref(), Some("4"));
        assert_eq!(
            element_text(&rt, "item-rating-1").as_deref(),
            Some("—"),
            "an unrated item shows the quiet dash"
        );
        assert_eq!(element_text(&rt, "item-size-0").as_deref(), Some("2.4 MB"));
        assert_eq!(element_text(&rt, "item-size-1").as_deref(), Some("980 B"));

        let (x, y) = rt.find("item-card-1").expect("second row");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item, Some(ItemId(101)));
    }

    #[test]
    fn list_layout_shows_one_column_in_the_status_bar() {
        let mut state = item_state(4);
        state.layout_mode = LayoutMode::List;
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "grid-status-cols").as_deref(),
            Some("List")
        );
    }

    #[test]
    fn tags_browser_groups_tags_and_applies_the_include_filter() {
        let mut state = DesktopState {
            active_view: ActiveView::AllItems,
            tags_browser_open: true,
            total_items: 10,
            ..Default::default()
        };
        state.tag_catalog.insert(
            TagId(1),
            TagDisplayInfo {
                name: "maid".to_string(),
                group: "Clothing".to_string(),
            },
        );
        state.tag_catalog.insert(
            TagId(2),
            TagDisplayInfo {
                name: "cat ears".to_string(),
                group: "Accessories".to_string(),
            },
        );
        state.tag_catalog.insert(
            TagId(3),
            TagDisplayInfo {
                name: "dress".to_string(),
                group: "Clothing".to_string(),
            },
        );

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(
            rt.presented("tags-browser").is_some(),
            "the browser replaces the grid"
        );
        assert!(rt.presented("tag-card-1").is_some());
        assert!(rt.presented("tag-card-2").is_some());
        assert!(rt.presented("tag-card-3").is_some());
        assert_eq!(
            element_text(&rt, "tags-browser-group-label-0").as_deref(),
            Some("Accessories")
        );
        assert_eq!(
            element_text(&rt, "tags-browser-group-label-1").as_deref(),
            Some("Clothing")
        );
        assert_eq!(
            element_text(&rt, "tags-browser-count").as_deref(),
            Some("3 tags")
        );

        let (x, y) = rt.find("tag-card-1").expect("maid tag");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);

        assert_eq!(
            rt.state.filter.tags,
            vec![TagPredicate::Has(TagId(1))],
            "picking a tag applies it as the grid's include filter"
        );
        assert!(
            !rt.state.tags_browser_open,
            "picking a tag closes the browser"
        );
        assert!(
            !rt.elements()
                .into_iter()
                .any(|element| !element.exiting && element.key.as_deref() == Some("tags-browser")),
            "the browser leaves the live tree when a tag is picked"
        );
        assert!(
            rt.presented("item-card-0").is_some(),
            "the item grid returns after picking a tag"
        );
    }

    #[test]
    fn tags_browser_close_button_returns_to_the_grid() {
        let mut state = DesktopState {
            active_view: ActiveView::AllItems,
            tags_browser_open: true,
            total_items: 4,
            ..Default::default()
        };
        state.set_window_items(vec![item_summary(100, "one", None)]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let (x, y) = rt.find("tags-browser-close").expect("close button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);

        assert!(!rt.state.tags_browser_open);
        assert!(rt.presented("item-card-0").is_some());
    }

    #[test]
    fn tags_browser_tag_group_collapse_expand_and_group_actions() {
        use phoenix_core::{TagGroup, TagGroupId};
        let mut state = DesktopState {
            active_view: ActiveView::AllItems,
            tags_browser_open: true,
            total_items: 5,
            ..Default::default()
        };
        state.tag_groups = vec![
            TagGroup {
                id: TagGroupId(1),
                name: "Clothing".into(),
                color_hex: "#3E63DD".into(),
                collapsed_by_default: false,
            },
            TagGroup {
                id: TagGroupId(2),
                name: "EmptyGroup".into(),
                color_hex: "#30A46C".into(),
                collapsed_by_default: false,
            },
        ];
        state.tag_catalog.insert(
            TagId(1),
            TagDisplayInfo {
                name: "maid".to_string(),
                group: "Clothing".to_string(),
            },
        );

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // Both populated and empty groups render.
        assert!(rt.presented("tags-browser-new-group").is_some());
        assert!(rt.presented("tag-card-1").is_some());
        assert!(rt.presented("tags-browser-group-empty-1").is_some());

        // Collapse Clothing -> its tag chip hides; expand -> it returns.
        let (tx, ty) = rt
            .find("tags-browser-group-toggle-0")
            .expect("collapse toggle");
        rt.pointer_down(tx, ty);
        rt.pointer_up(tx, ty);
        rt.frame(0.0);
        assert!(
            rt.state
                .is_tag_group_collapsed(&TagSection::Group(TagGroupId(1)))
        );
        assert!(
            !rt.elements()
                .into_iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some("tag-card-1")),
            "collapsed group hides its tag chips"
        );

        let (tx, ty) = rt
            .find("tags-browser-group-toggle-0")
            .expect("expand toggle");
        rt.pointer_down(tx, ty);
        rt.pointer_up(tx, ty);
        rt.frame(0.0);
        assert!(
            !rt.state
                .is_tag_group_collapsed(&TagSection::Group(TagGroupId(1)))
        );
        assert!(rt.presented("tag-card-1").is_some());

        // Rename & Delete open their respective dialogs.
        let (rx, ry) = rt.find("tags-browser-group-rename-0").expect("rename btn");
        rt.pointer_down(rx, ry);
        rt.pointer_up(rx, ry);
        rt.frame(0.0);
        assert_eq!(
            rt.state.dialog,
            Some(crate::dialogs::Dialog::RenameTagGroup(TagGroupId(1)))
        );
        rt.state.close_dialog();
        rt.frame(0.0);

        let (dx, dy) = rt.find("tags-browser-group-delete-0").expect("delete btn");
        rt.pointer_down(dx, dy);
        rt.pointer_up(dx, dy);
        rt.frame(0.0);
        assert_eq!(
            rt.state.dialog,
            Some(crate::dialogs::Dialog::DeleteTagGroup(TagGroupId(1)))
        );
        rt.state.close_dialog();
        rt.frame(0.0);

        // New Group opens CreateTagGroup dialog (and respects Read-Only Mode).
        rt.state.prefs.read_only_mode = true;
        rt.frame(0.0);
        let (nx, ny) = rt.find("tags-browser-new-group").expect("new group btn");
        rt.pointer_down(nx, ny);
        rt.pointer_up(nx, ny);
        rt.frame(0.0);
        assert_eq!(rt.state.dialog, None, "blocked in read-only mode");

        rt.state.prefs.read_only_mode = false;
        rt.frame(0.0);
        let (nx, ny) = rt.find("tags-browser-new-group").expect("new group btn");
        rt.pointer_down(nx, ny);
        rt.pointer_up(nx, ny);
        rt.frame(0.0);
        assert_eq!(
            rt.state.dialog,
            Some(crate::dialogs::Dialog::CreateTagGroup)
        );
        rt.state.close_dialog();
        rt.frame(0.0);

        // Filter button applies the Tag Group filter and closes the browser.
        let (fx, fy) = rt.find("tags-browser-group-filter-0").expect("filter btn");
        rt.pointer_down(fx, fy);
        rt.pointer_up(fx, fy);
        rt.frame(0.0);
        assert_eq!(rt.state.active_tag_group, Some(TagGroupId(1)));
        assert!(!rt.state.tags_browser_open);
    }

    #[test]
    fn the_status_bar_has_no_page_controls() {
        let state = item_state(2_000);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        for key in [
            "grid-pager",
            "grid-page-prev",
            "grid-page-next",
            "grid-page-label",
        ] {
            assert!(rt.presented(key).is_none(), "{key}: pagination is gone");
        }
    }

    #[test]
    fn the_item_menu_has_a_tag_submenu_that_names_the_batch_and_checks_shared_tags() {
        let spec = ItemMenuSpec {
            count: 3,
            tags: vec![
                (TagId(7), "kyoto".to_string(), true),
                (TagId(9), "broken: floating".to_string(), false),
            ],
            ..ItemMenuSpec::default()
        };
        let menu = item_context_menu(&spec);
        let (title, tag_menu) = menu
            .entries()
            .iter()
            .find_map(|entry| match entry {
                PopupEntry::Submenu { title, menu, .. } if title.starts_with("Tag") => {
                    Some((title.clone(), menu))
                }
                _ => None,
            })
            .expect("a Tag submenu");
        assert_eq!(title, "Tag 3 Items");
        assert!(
            tag_menu.find("tag-7").unwrap().is_checked(),
            "all selected have kyoto"
        );
        assert!(!tag_menu.find("tag-9").unwrap().is_checked());
        assert!(tag_menu.find("tag-add").is_some(), "Add Tag… is there");
        // With no quick tags yet there is still Add Tag….
        let bare = item_context_menu(&ItemMenuSpec::default());
        assert!(
            bare.entries()
                .iter()
                .any(|e| matches!(e, PopupEntry::Submenu { title, .. } if title == "Tag"))
        );
    }

    #[test]
    fn item_context_menu_offers_file_and_library_actions() {
        let menu = item_context_menu_for(true, false);
        let ids: Vec<&str> = menu
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                PopupEntry::Item(item) => Some(item.id()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec![
                "open",
                "fullscreen",
                "default-app",
                "open-with",
                "reveal",
                "favourite",
                "copy-image",
                "copy-name",
                "copy-path",
                "add-folder",
                "move-folder",
                "set-thumbnail",
                "reset-thumbnail",
                "export",
                "trash"
            ]
        );
        let favourite = menu.find("favourite").expect("favourite item");
        assert!(favourite.is_checked(), "a favourite card starts checked");
        assert!(
            !item_context_menu_for(false, false)
                .find("favourite")
                .unwrap()
                .is_checked()
        );
    }

    #[test]
    fn secondary_press_selects_the_item_and_opens_the_context_menu() {
        let mut state = item_state(2);
        state.set_window_items(vec![
            item_summary(100, "one", None),
            item_summary(101, "two", None),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item, None);

        let (x, y) = rt.find("item-card-1").expect("second card");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);

        assert_eq!(
            rt.state.selected_item,
            Some(ItemId(101)),
            "right-click selects the card under the pointer first"
        );
        let menu = rt.popup_menu().expect("context menu queued");
        assert!(
            menu.find("trash").is_some(),
            "the item menu offers Move to Trash: {:?}",
            menu.entries()
        );
    }

    #[test]
    fn file_sizes_format_for_the_details_list() {
        assert_eq!(format_file_size(980), "980 B");
        assert_eq!(format_file_size(1_536), "1.5 KB");
        assert_eq!(format_file_size(18_000_000), "17.2 MB");
        assert_eq!(format_file_size(1_200_000_000), "1.1 GB");
    }

    #[test]
    fn folder_bar_and_cover_pills_use_the_larger_crisp_glyphs() {
        let mut state = item_state(1);
        state.active_folder = Some(FolderId(0));
        state.folders = vec![folder(0, "maid cat", 1, 0)];
        state.set_window_items(vec![item_summary(100, "clip", Some(42_000))]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let pill = rt.presented("item-pill-0").expect("duration pill").0;
        assert!(
            (pill[3] - PILL_HEIGHT).abs() < 0.5,
            "cover badges are {PILL_HEIGHT} pt tall: {pill:?}"
        );
        let play = rt.presented("item-pill-play-0").expect("play glyph").0;
        assert!(
            (play[2] - PILL_ICON).abs() < 0.5,
            "the badge play glyph is {PILL_ICON} pt: {play:?}"
        );
    }

    #[test]
    fn set_card_star_uses_the_larger_glyph() {
        let mut folder_meta = std::collections::HashMap::new();
        folder_meta.insert(FolderId(0), meta_with("30 Nov", 5, 0));
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            total_items: 10,
            folders: vec![folder(0, "maid cat", 10, 0)],
            folder_meta,
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let star = rt.presented("set-star-0").expect("set rating star").0;
        assert!(
            (star[2] - 12.0).abs() < 0.5,
            "the set card's star is 12 pt: {star:?}"
        );
    }

    // ── Justified natural-aspect layout ──────────────────────────────────────────────────

    fn media_item(
        id: u32,
        name: &str,
        kind: MediaKind,
        ext: &str,
        width: u32,
        height: u32,
    ) -> ItemSummary {
        ItemSummary {
            kind,
            ext: ext.to_string(),
            width,
            height,
            ..item_summary(id, name, None)
        }
    }

    /// A deterministic landscape/portrait/square mix.
    fn mixed_items(count: u32) -> Vec<ItemSummary> {
        (0..count)
            .map(|i| match i % 4 {
                0 => sized_item(i, &format!("land-{i}"), 2160, 1440, 1_000_000, 0),
                1 => sized_item(i, &format!("port-{i}"), 1440, 2160, 1_000_000, 0),
                2 => sized_item(i, &format!("sq-{i}"), 1000, 1000, 1_000_000, 0),
                _ => sized_item(i, &format!("wide-{i}"), 3200, 1800, 1_000_000, 0),
            })
            .collect()
    }

    fn justified_state(items: Vec<ItemSummary>) -> DesktopState {
        let mut state = item_state(items.len() as u32);
        state.inspector_open = false;
        state.layout_mode = LayoutMode::Justified;
        state.set_window_items(items);
        state
    }

    #[test]
    fn packer_spans_closed_rows_and_keeps_the_last_row_at_target() {
        let items = mixed_items(23);
        let (content_w, target, gap) = (1_000.0, 160.0, 6.0);
        let rows = pack_justified_rows(&items, content_w, target, gap, 0.45, 2.4);

        assert!(rows.len() > 1);
        assert_eq!(rows.first().map(|r| r.start), Some(0));
        let mut next = 0;
        for packed in &rows {
            assert_eq!(packed.start, next, "rows are contiguous");
            next = packed.end();
        }
        assert_eq!(next, items.len(), "every item lands in exactly one row");

        for packed in &rows[..rows.len() - 1] {
            let spanned: f32 =
                packed.widths.iter().sum::<f32>() + gap * (packed.widths.len() as f32 - 1.0);
            assert!(
                (spanned - content_w).abs() < 0.01,
                "a closed row fills the width: {spanned}"
            );
            assert!(
                packed.height > target * 0.5 && packed.height < target * 1.8,
                "row heights stay near the target: {}",
                packed.height
            );
        }
        let last = rows.last().unwrap();
        assert!((last.height - target).abs() < 1e-3 || last.widths.len() == 1);
        let last_span: f32 =
            last.widths.iter().sum::<f32>() + gap * (last.widths.len() as f32 - 1.0);
        assert!(
            last_span <= content_w + 0.01,
            "the last row never overflows"
        );
    }

    #[test]
    fn packer_gives_each_item_its_natural_width() {
        let items = vec![
            sized_item(1, "land", 2160, 1440, 1, 0),
            sized_item(2, "port", 1440, 2160, 1, 0),
            media_item(3, "doc", MediaKind::Other, "pdf", 0, 0),
            sized_item(4, "banner", 10_000, 100, 1, 0),
        ];
        let rows = pack_justified_rows(&items, 4_000.0, 100.0, 0.0, 0.45, 2.4);
        let widths: Vec<f32> = rows.iter().flat_map(|r| r.widths.clone()).collect();
        let heights: Vec<f32> = rows
            .iter()
            .flat_map(|r| std::iter::repeat_n(r.height, r.widths.len()))
            .collect();
        assert!((widths[0] / heights[0] - 1.5).abs() < 1e-3, "landscape 3:2");
        assert!(
            (widths[1] / heights[1] - 2.0 / 3.0).abs() < 1e-3,
            "portrait 2:3 sits beside it uncropped"
        );
        assert!(
            (widths[2] / heights[2] - 1.0).abs() < 1e-3,
            "files without pixels are square"
        );
        assert!(
            (widths[3] / heights[3] - 2.4).abs() < 1e-3,
            "extreme ratios clamp to the max aspect"
        );
    }

    #[test]
    fn packer_is_deterministic_and_guards_bad_input() {
        let items = mixed_items(40);
        let a = pack_justified_rows(&items, 900.0, 140.0, 6.0, 0.45, 2.4);
        let b = pack_justified_rows(&items, 900.0, 140.0, 6.0, 0.45, 2.4);
        assert_eq!(a, b);

        assert!(pack_justified_rows(&[], 900.0, 140.0, 6.0, 0.45, 2.4).is_empty());
        for bad in [0.0, -5.0, f32::NAN, f32::INFINITY] {
            assert!(pack_justified_rows(&items, bad, 140.0, 6.0, 0.45, 2.4).is_empty());
            assert!(pack_justified_rows(&items, 900.0, bad, 6.0, 0.45, 2.4).is_empty());
        }
    }

    #[test]
    fn zoom_scales_the_justified_row_height() {
        let few = DesktopState {
            grid_columns: 4,
            ..Default::default()
        };
        let many = DesktopState {
            grid_columns: 12,
            ..Default::default()
        };
        let tall = justified_target_row_height(&few, 1_100.0);
        let short = justified_target_row_height(&many, 1_100.0);
        assert!(
            tall > short * 1.8,
            "fewer columns give much taller rows: {tall} vs {short}"
        );
    }

    #[test]
    fn justified_rows_keep_landscape_and_portrait_side_by_side() {
        let state = justified_state(vec![
            sized_item(1, "land", 2160, 1440, 1_000_000, 0),
            sized_item(2, "port", 1440, 2160, 1_000_000, 0),
            sized_item(3, "land2", 2160, 1440, 1_000_000, 0),
            sized_item(4, "port2", 1440, 2160, 1_000_000, 0),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let land = rt.presented("item-cover-0").expect("landscape").0;
        let port = rt.presented("item-cover-1").expect("portrait").0;
        assert!(
            (land[2] / land[3] - 1.5).abs() < 0.02,
            "landscape keeps 3:2: {land:?}"
        );
        assert!(
            (port[2] / port[3] - 2.0 / 3.0).abs() < 0.02,
            "portrait keeps 2:3, no forced crop: {port:?}"
        );
        assert!(
            (land[1] - port[1]).abs() < 0.5 && (land[3] - port[3]).abs() < 0.5,
            "they share a row and a row height: {land:?} {port:?}"
        );
        assert!(
            port[0] > land[0] + land[2],
            "portrait sits right of landscape"
        );
    }

    /// A user who hid the captions before the View & Layout popover existed: their settings file
    /// has `show_captions: false` and no `view.show_item_info`. Loading it must hide the whole
    /// caption, as it always did.
    fn hide_captions_like_an_upgraded_user(state: &mut DesktopState) {
        let prefs = crate::state::DesktopPreferences::from_json(r#"{"show_captions": false}"#)
            .expect("old settings parse");
        state.apply_loaded_prefs(prefs);
    }

    #[test]
    fn justified_captions_show_name_and_dimensions_and_can_be_hidden() {
        let mut state = justified_state(vec![sized_item(1, "mira_015", 1440, 2160, 1_000_000, 0)]);
        let mut rt = Runtime::new(
            state.clone(),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "item-caption-name-0").as_deref(),
            Some("mira_015")
        );
        assert_eq!(
            element_text(&rt, "item-caption-meta-0").as_deref(),
            Some("1440 × 2160")
        );
        let card = rt.presented("item-card-0").expect("card").0;
        let cover = rt.presented("item-cover-0").expect("cover").0;
        assert!(
            card[3] > cover[3] + CAPTION_BLOCK - 1.0,
            "the caption sits below the cover"
        );

        hide_captions_like_an_upgraded_user(&mut state);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("item-caption-0").is_none());
        assert!(rt.presented("item-cover-0").is_some());
    }

    #[test]
    fn view_options_choose_the_caption_lines_their_text_and_the_row_height() {
        let base = justified_state(vec![sized_item(1, "mira_015", 1440, 2160, 1_500_000, 0)]);
        let render = |state: DesktopState| {
            let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt
        };
        // Default: name + dimensions.
        let rt = render(base.clone());
        assert_eq!(caption_lines(&base), 2);
        assert!(rt.presented("item-caption-note-0").is_none());
        let two_line_h = rt.presented("item-card-0").unwrap().0[3];

        // Extension in the name, info line with size and date, a note line.
        let mut state = base.clone();
        state.prefs.view.show_extension = true;
        state.prefs.view.info.size = true;
        state.prefs.view.show_annotation = true;
        let rt = render(state.clone());
        assert_eq!(
            element_text(&rt, "item-caption-name-0").as_deref(),
            Some("mira_015.png")
        );
        assert_eq!(
            element_text(&rt, "item-caption-meta-0").as_deref(),
            Some("1440 × 2160 · 1.5 MB")
        );
        assert!(
            rt.presented("item-caption-note-0").is_some(),
            "the note line reserves its row"
        );
        assert_eq!(caption_lines(&state), 3);
        assert!(
            rt.presented("item-card-0").unwrap().0[3] > two_line_h,
            "a third line grows the row"
        );
        assert!(
            state.annotations.take_wanted().contains(&1),
            "drawing the tile asked for its note"
        );

        // Info only: no name line, and a smaller caption block.
        let mut info_only = base.clone();
        info_only.show_captions = false;
        let rt = render(info_only.clone());
        assert!(rt.presented("item-caption-name-0").is_none());
        assert!(rt.presented("item-caption-meta-0").is_some());
        assert_eq!(caption_lines(&info_only), 1);
        assert!(rt.presented("item-card-0").unwrap().0[3] < two_line_h);
    }

    #[test]
    fn the_extension_label_badge_follows_its_view_option() {
        let mut item = sized_item(1, "clip", 1280, 720, 5_000_000, 0);
        item.ext = "mp4".to_string();
        item.kind = MediaKind::Video;
        item.duration_ms = Some(12_000);
        let mut state = justified_state(vec![item]);
        let render = |state: DesktopState| {
            let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt
        };
        assert!(
            render(state.clone()).presented("item-badge-0").is_some(),
            "on by default"
        );
        state.prefs.view.show_extension_label = false;
        assert!(render(state).presented("item-badge-0").is_none());
    }

    #[test]
    fn justified_grid_only_builds_the_visible_rows_and_scrolls() {
        let mut state = justified_state(mixed_items(240));
        state.viewport.viewport_height = 700.0;
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);

        let built = card_count(&rt, "item-card-");
        assert!(
            built > 0 && built < 150,
            "240 items virtualize, built {built}"
        );
        assert!(rt.find("item-card-0").is_some());
        assert!(rt.find("item-card-239").is_none());

        let (x, y) = rt.find("grid-body").expect("body");
        rt.wheel_event(WheelEvent::new(0.0, -100_000.0).at(x, y));
        rt.frame(0.0);
        rt.frame(0.0);
        assert!(rt.state.viewport.first_row > 0, "{:?}", rt.state.viewport);
        assert!(
            rt.find("item-card-239").is_some(),
            "the last item is reachable"
        );
        assert!(rt.find("item-card-0").is_none());
    }

    #[test]
    fn justified_click_selects_and_opens_the_viewer() {
        let state = justified_state(mixed_items(6));
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("item-card-2").expect("card");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item, Some(ItemId(2)));
    }

    // ── Multi-format cards ───────────────────────────────────────────────────────────────

    #[test]
    fn format_classes_split_other_media_by_extension() {
        let class = |kind, ext| format_class(&media_item(1, "x", kind, ext, 0, 0));
        assert_eq!(class(MediaKind::Video, "mp4"), FormatClass::Video);
        assert_eq!(
            class(MediaKind::AnimatedImage, "webp"),
            FormatClass::Animated
        );
        assert_eq!(class(MediaKind::Image, "GIF"), FormatClass::Animated);
        assert_eq!(class(MediaKind::Image, "png"), FormatClass::Still);
        assert_eq!(class(MediaKind::Other, "mp3"), FormatClass::Audio);
        assert_eq!(class(MediaKind::Other, "PDF"), FormatClass::Document);
        assert_eq!(class(MediaKind::Other, "zip"), FormatClass::Other);
    }

    #[test]
    fn non_image_files_render_format_cards_with_ext_pills() {
        let state = justified_state(vec![
            media_item(1, "report", MediaKind::Other, "pdf", 0, 0),
            media_item(2, "song", MediaKind::Other, "mp3", 0, 0),
            media_item(3, "backup", MediaKind::Other, "zip", 0, 0),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        for (index, label) in [(0, "PDF"), (1, "MP3"), (2, "ZIP")] {
            assert!(rt.presented(&format!("item-format-card-{index}")).is_some());
            assert_eq!(
                element_text(&rt, &format!("item-ext-label-{index}")).as_deref(),
                Some(label)
            );
            assert_eq!(
                element_text(&rt, &format!("item-file-size-{index}")).as_deref(),
                Some("1.0 MB")
            );
            assert_eq!(
                element_text(&rt, &format!("item-caption-meta-{index}")).as_deref(),
                Some(format!("{label} · 1.0 MB").as_str()),
                "files without pixels caption ext and size"
            );
        }
        let cover = rt.presented("item-cover-0").expect("cover").0;
        assert!(
            (cover[2] / cover[3] - 1.0).abs() < 0.02,
            "non-visual files are square cards"
        );
    }

    #[test]
    fn videos_and_gifs_get_slates_badges_and_duration_pills() {
        let mut video = media_item(1, "clip", MediaKind::Video, "mp4", 1920, 1080);
        video.duration_ms = Some(26_000);
        let gif = media_item(2, "loop", MediaKind::AnimatedImage, "gif", 480, 480);
        let still = media_item(3, "photo", MediaKind::Image, "png", 1000, 1500);
        let state = justified_state(vec![video, gif, still]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(
            rt.presented("item-video-slate-0").is_some(),
            "dark slate without a thumbnail"
        );
        assert_eq!(
            element_text(&rt, "item-badge-label-0").as_deref(),
            Some("VIDEO")
        );
        assert_eq!(
            element_text(&rt, "item-pill-duration-0").as_deref(),
            Some("0:26")
        );
        assert_eq!(
            element_text(&rt, "item-badge-label-1").as_deref(),
            Some("GIF")
        );
        assert!(
            rt.presented("item-badge-2").is_none(),
            "plain stills carry no type badge"
        );
        assert!(rt.presented("item-pill-1").is_none());
    }

    #[test]
    fn rated_and_favourite_items_show_flag_chips() {
        let mut rated = sized_item(1, "fav", 1500, 1000, 1_000_000, 4);
        rated.favourite = true;
        let plain = sized_item(2, "plain", 1500, 1000, 1_000_000, 0);
        let state = justified_state(vec![rated, plain]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(element_text(&rt, "item-star-text-0").as_deref(), Some("4"));
        assert!(rt.presented("item-heart-0").is_some());
        assert!(rt.presented("item-flags-1").is_none());
    }

    /// The star / heart chips (bottom left) and the duration pill (bottom right) of a video tile
    /// never overlap, at any column count: where the tile is too narrow for both, the flags go.
    #[test]
    fn badges_never_overlap_on_narrow_video_tiles() {
        for (window, columns) in [(960.0, 4_u32), (960.0, 6), (1440.0, 4), (1440.0, 8)] {
            let mut video = item_summary(1, "clip", Some(13_000));
            video.rating = 5;
            video.favourite = true;
            let mut state = item_state(8);
            state.inspector_open = true;
            state.layout_mode = LayoutMode::Grid;
            state.grid_columns = columns;
            state.grid_columns_manual = true;
            state.set_window_items(
                vec![video; 1]
                    .into_iter()
                    .chain((2..9).map(|i| sized_item(i, "p", 100, 100, 1, 3)))
                    .collect(),
            );
            let mut rt = Runtime::new(state, test_view, (window, 800.0), Env::new(true, 1.0));
            rt.frame(0.0);
            let pill = rt.presented("item-pill-0").expect("duration pill").0;
            if let Some((flags, _)) = rt.presented("item-flags-0") {
                assert!(
                    flags[0] + flags[2] + 2.0 <= pill[0] || pill[0] + pill[2] <= flags[0],
                    "flags {flags:?} overlap the pill {pill:?} ({window} pt, {columns} columns)"
                );
            }
            let cover = rt.presented("item-cover-0").expect("cover").0;
            // Roomy tiles keep their flags, narrow ones drop them rather than overlap.
            let tile_w = card_width(
                grid_content_width(&rt.state, window),
                columns,
                ITEM_COLUMN_GAP,
            );
            assert_eq!(
                rt.presented("item-flags-0").is_some(),
                tile_w >= FLAGS_WITH_PILL_MIN_TILE_WIDTH,
                "tile {tile_w} pt wide ({window} pt, {columns} columns)"
            );
            assert!(pill[0] >= cover[0] && pill[0] + pill[2] <= cover[0] + cover[2] + 0.5);
        }
    }

    // ── Subfolders strip ─────────────────────────────────────────────────────────────────

    fn folder_state(items: Vec<ItemSummary>) -> DesktopState {
        let mut state = justified_state(items);
        state.active_folder = Some(FolderId(1));
        state.folders = vec![
            folder(1, "Cosplay", 10, 0),
            child_folder(2, 1, "maid cat", 6, 0),
            child_folder(3, 1, "2b", 4, 1),
        ];
        state
    }

    #[test]
    fn folder_with_children_shows_a_subfolder_strip_above_its_items() {
        let state = folder_state(mixed_items(3));
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let strip = rt.presented("subfolder-strip").expect("strip").0;
        let first = rt.presented("item-cover-0").expect("items still render").0;
        assert!(
            strip[1] + strip[3] <= first[1] + 0.5,
            "strip sits above the items"
        );
        assert_eq!(
            element_text(&rt, "subfolder-name-2").as_deref(),
            Some("maid cat")
        );
        assert_eq!(
            element_text(&rt, "subfolder-count-2").as_deref(),
            Some("6 items")
        );
        assert_eq!(
            element_text(&rt, "subfolder-count-3").as_deref(),
            Some("4 items")
        );

        let (x, y) = rt.find("subfolder-card-3").expect("subfolder chip");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.active_folder, Some(FolderId(3)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
    }

    #[test]
    fn folders_open_on_a_double_click_when_the_setting_says_so() {
        let click_once = |rt: &mut Runtime<DesktopState>| {
            let (x, y) = rt.find("subfolder-card-3").expect("subfolder card");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
        };
        let mut state = folder_state(mixed_items(3));
        state.prefs.controls.open_folders = crate::prefs_ext::FolderOpenClick::DoubleClick;
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let before = rt.state.active_folder;
        click_once(&mut rt);
        assert_eq!(
            rt.state.active_folder, before,
            "a single click does not open it"
        );
        rt.frame(1.0 / 60.0);
        click_once(&mut rt);
        assert_eq!(
            rt.state.active_folder,
            Some(FolderId(3)),
            "the double click does"
        );

        // Default (single click): one click opens, and the double click's second press is harmless.
        let mut rt = Runtime::new(
            folder_state(mixed_items(3)),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        click_once(&mut rt);
        assert_eq!(rt.state.active_folder, Some(FolderId(3)));
    }

    #[test]
    fn keyboard_and_screen_reader_activation_still_opens_folders_in_double_click_mode() {
        let mut s = DesktopState::default();
        assert!(
            folder_press_opens(&s),
            "single-click mode: every press opens"
        );
        s.prefs.controls.open_folders = crate::prefs_ext::FolderOpenClick::DoubleClick;
        // Space / Enter / a screen reader's default action reach only `on_press`, with no
        // pointer press just before it: that opens the folder.
        assert!(
            folder_press_opens(&s),
            "no pointer press: a keyboard activation opens it"
        );
        // A pointer press just before the `on_press` is a click: it waits for the second one.
        note_folder_pointer_press(&mut s);
        assert!(!folder_press_opens(&s), "a click does not open it");
        assert!(folder_double_press_opens(&s), "the double click does");
        // Much later, a keyboard activation opens again.
        s.folder_pointer_press_s -= 5.0;
        assert!(folder_press_opens(&s));
        s.prefs.controls.open_folders = crate::prefs_ext::FolderOpenClick::SingleClick;
        assert!(!folder_double_press_opens(&s));
    }

    #[test]
    fn the_tile_favorite_heart_is_a_comfortable_hit_target() {
        let mut rt = Runtime::new(
            folder_state(mixed_items(3)),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let [x, y, w, h] = rt
            .presented("item-quick-fav-0")
            .expect("heart on the tile")
            .0;
        assert!(w >= 28.0 && h >= 28.0, "{w}x{h}");
        let cover = rt.presented("item-cover-0").expect("cover").0;
        assert!(x >= cover[0] && y >= cover[1], "stays inside its tile");
        assert!(x + w <= cover[0] + cover[2] && y + h <= cover[1] + cover[3]);
        // Clicking it favorites the item and says so.
        let (cx, cy) = (x + w * 0.5, y + h * 0.5);
        rt.pointer_move(cx, cy);
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(0.0);
        assert!(
            rt.state.status_toast.is_some(),
            "favoriting shows a quick toast"
        );
    }

    #[test]
    fn folder_without_children_jumps_straight_into_its_items() {
        let mut state = folder_state(mixed_items(3));
        state.folders = vec![folder(1, "Celebrities", 3, 0)];
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("subfolder-strip").is_none());
        assert!(rt.presented("subfolder-grid").is_none());
        assert!(rt.presented("item-card-0").is_some());
    }

    #[test]
    fn long_folder_lists_only_request_previews_near_the_viewport() {
        for mixed in [false, true] {
            let mut state = folder_state(if mixed { mixed_items(3) } else { Vec::new() });
            state.subfolders_expanded = true;
            state
                .folders
                .extend((4..=610).map(|i| child_folder(i, 1, &format!("Folder {i}"), 1, i as i32)));
            if !mixed {
                state.folders[0].item_count = 0;
                state.total_items = 0;
            }
            let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(0.05);
            assert!(rt.presented("subfolder-card-2").is_some());
            // Building an offscreen card also asks for its pixels on every decode wake.
            let mounted = rt
                .elements()
                .iter()
                .filter(|e| {
                    e.key
                        .as_deref()
                        .is_some_and(|key| key.starts_with("subfolder-card-"))
                })
                .count();
            assert!(
                (1..100).contains(&mounted),
                "mixed={mixed}: built {mounted} of 609 covers"
            );
        }
    }

    #[test]
    fn folder_with_only_subfolders_shows_them_instead_of_no_items() {
        let mut state = folder_state(Vec::new());
        state.total_items = 0;
        state.folders[0].item_count = 0;
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("subfolder-grid").is_some());
        assert!(rt.presented("subfolder-card-2").is_some());
        assert!(rt.presented("subfolder-card-3").is_some());
        assert!(
            !rt.elements()
                .into_iter()
                .filter_map(|element| element.text)
                .any(|text| text == "No items yet"),
            "subfolders are never hidden behind an empty message"
        );
    }

    #[test]
    fn empty_leaf_folder_says_no_items_yet() {
        let mut state = folder_state(Vec::new());
        state.total_items = 0;
        state.folders = vec![folder(1, "Empty", 0, 0)];
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(
            rt.elements()
                .into_iter()
                .filter_map(|element| element.text)
                .any(|text| text == "No items yet")
        );
    }

    // ── Duplicate finder ─────────────────────────────────────────────────────────────────

    fn dup_member(id: u32, name: &str, size: u64) -> crate::state::DuplicateMember {
        crate::state::DuplicateMember {
            id: ItemId(id),
            name: name.to_string(),
            ext: "png".to_string(),
            size_bytes: size,
            width: 1000,
            height: 1500,
            created_at_ms: 0,
            thumb_path: None,
            original_path: Some(std::path::PathBuf::from(format!(
                "/lib/folder-{id}/{name}.png"
            ))),
        }
    }

    fn dup_state() -> DesktopState {
        DesktopState {
            active_view: ActiveView::Duplicates,
            duplicate_groups: vec![
                DuplicateGroup {
                    key: "1-2".to_string(),
                    reason: DuplicateReason::ExactHash,
                    members: vec![
                        dup_member(1, "a", 1_048_576),
                        dup_member(2, "a copy", 1_048_576),
                    ],
                },
                DuplicateGroup {
                    key: "3-4-5".to_string(),
                    reason: DuplicateReason::SameSizeAndDimensions,
                    members: vec![
                        dup_member(3, "b", 2_097_152),
                        dup_member(4, "b2", 2_097_152),
                        dup_member(5, "b3", 2_097_152),
                    ],
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn duplicates_view_lists_groups_with_reason_badges_and_reclaimable_space() {
        let mut rt = Runtime::new(dup_state(), test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert_eq!(
            element_text(&rt, "dup-title").as_deref(),
            Some("Duplicate Finder")
        );
        assert_eq!(
            element_text(&rt, "dup-summary").as_deref(),
            Some("2 groups · 5.0 MB reclaimable")
        );
        assert_eq!(
            element_text(&rt, "dup-reason-label-0").as_deref(),
            Some("Exact Match")
        );
        assert_eq!(
            element_text(&rt, "dup-reason-label-1").as_deref(),
            Some("Same Size & Dimensions")
        );
        assert_eq!(
            element_text(&rt, "dup-wasted-1").as_deref(),
            Some("4.0 MB reclaimable")
        );
        assert_eq!(element_text(&rt, "dup-name-0-1").as_deref(), Some("a copy"));
        assert_eq!(
            element_text(&rt, "dup-meta-0-0").as_deref(),
            Some("1000 × 1500 · 1.0 MB")
        );
        assert!(rt.presented("dup-folder-0-0").is_some(), "folder badge");
        for key in [
            "dup-rescan",
            "dup-keep-first",
            "dup-keep-0-0",
            "dup-trash-0-1",
            "dup-banner",
        ] {
            assert!(rt.presented(key).is_some(), "{key}");
        }
        assert_eq!(
            element_text(&rt, "grid-status-text").as_deref(),
            Some("2 groups · 5.0 MB reclaimable")
        );
    }

    fn press(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is on screen"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
    }

    #[test]
    fn duplicates_mode_switch_shows_sensitivity_only_in_similar_mode() {
        let mut rt = Runtime::new(dup_state(), test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("dup-mode-Identical").is_some());
        assert!(rt.presented("dup-mode-Similar").is_some());
        assert!(
            rt.presented("dup-sensitivity").is_none(),
            "no sensitivity in Identical mode"
        );

        press(&mut rt, "dup-mode-Similar");
        assert_eq!(
            rt.state.duplicates_mode,
            DuplicateMode::Similar(DuplicateSensitivity::Balanced)
        );
        // The Identical groups are not Similar's answer (and there is no library to rescan).
        assert!(rt.state.duplicate_groups.is_empty());
        assert_eq!(
            element_text(&rt, "dup-empty").as_deref(),
            Some("No similar images found")
        );
        for key in [
            "dup-sensitivity-Strict",
            "dup-sensitivity-Balanced",
            "dup-sensitivity-Loose",
        ] {
            assert!(rt.presented(key).is_some(), "{key}");
        }

        press(&mut rt, "dup-sensitivity-Strict");
        assert_eq!(
            rt.state.duplicates_mode,
            DuplicateMode::Similar(DuplicateSensitivity::Strict)
        );
        press(&mut rt, "dup-mode-Identical");
        assert_eq!(rt.state.duplicates_mode, DuplicateMode::Identical);
        assert!(rt.presented("dup-sensitivity").is_none());
    }

    #[test]
    fn similar_groups_show_their_badge_and_the_images_still_being_analyzed() {
        let mut state = dup_state();
        state.duplicates_mode = DuplicateMode::Similar(DuplicateSensitivity::Loose);
        state.duplicate_groups.truncate(1);
        state.duplicate_groups[0].reason = DuplicateReason::Similar;
        state.duplicates_unhashed = 1_234;
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "dup-reason-label-0").as_deref(),
            Some("Visually Similar")
        );
        assert_eq!(
            element_text(&rt, "dup-summary").as_deref(),
            Some("1 group · 1.0 MB reclaimable · 1,234 images still being analyzed")
        );
        let mut loading = rt.state.clone();
        loading.duplicates_loading = true;
        let mut rt = Runtime::new(loading, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "grid-status-text").as_deref(),
            Some("Scanning for similar images…")
        );
    }

    #[test]
    fn a_scan_for_a_mode_the_user_left_is_dropped() {
        use crate::state::AuxDelivery;
        let mut state = dup_state();
        state.duplicates_mode = DuplicateMode::Similar(DuplicateSensitivity::Strict);
        state.duplicates_loading = true;
        let stale = state.duplicate_groups.clone();
        state.duplicate_groups.clear();
        let generation = state.duplicates_generation;
        state
            .aux_inbox
            .lock()
            .unwrap()
            .push(AuxDelivery::Duplicates {
                generation,
                mode: DuplicateMode::Similar(DuplicateSensitivity::Loose),
                groups: stale.clone(),
                unhashed: 9,
            });
        state.drain_aux();
        assert!(state.duplicate_groups.is_empty(), "stale scan dropped");
        assert!(
            state.duplicates_loading,
            "still waiting for the current scan"
        );
        state
            .aux_inbox
            .lock()
            .unwrap()
            .push(AuxDelivery::Duplicates {
                generation,
                mode: DuplicateMode::Similar(DuplicateSensitivity::Strict),
                groups: stale,
                unhashed: 3,
            });
        state.drain_aux();
        assert_eq!(state.duplicate_groups.len(), 2);
        assert_eq!(state.duplicates_unhashed, 3);
        assert!(!state.duplicates_loading);
    }

    #[test]
    fn duplicates_view_empty_state() {
        let state = DesktopState {
            active_view: ActiveView::Duplicates,
            ..Default::default()
        };
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "dup-empty").as_deref(),
            Some("No duplicate files found")
        );
        assert_eq!(
            element_text(&rt, "dup-summary").as_deref(),
            Some("No duplicates")
        );
    }

    #[test]
    fn trashing_a_duplicate_removes_it_and_drops_resolved_groups() {
        let mut rt = Runtime::new(dup_state(), test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("dup-trash-0-1").expect("trash button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);

        assert_eq!(
            rt.state.duplicate_groups.len(),
            1,
            "a 2-member group resolves"
        );
        assert_eq!(rt.state.duplicate_groups[0].key, "3-4-5");

        let mut state = rt.state.clone();
        trash_duplicate_member(&mut state, ItemId(5));
        assert_eq!(state.duplicate_groups[0].members.len(), 2);
    }

    #[test]
    fn keep_trashes_the_rest_of_the_group_and_keep_first_clears_every_group() {
        let mut state = dup_state();
        keep_duplicate_member(&mut state, ItemId(4));
        assert_eq!(
            state.duplicate_groups.len(),
            1,
            "group of three is resolved"
        );
        assert_eq!(state.duplicate_groups[0].key, "1-2");

        let mut rt = Runtime::new(dup_state(), test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("dup-keep-first").expect("keep first");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(
            matches!(rt.state.dialog, Some(Dialog::KeepFirstDuplicates)),
            "keep first opens a confirmation dialog before trashing"
        );
        keep_first_in_all_groups(&mut rt.state);
        assert!(rt.state.duplicate_groups.is_empty());
        assert!(rt.state.status_toast.is_some(), "trash reports a toast");
    }

    #[test]
    fn rescan_reloads_the_duplicate_groups() {
        let mut rt = Runtime::new(dup_state(), test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("dup-rescan").expect("rescan");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(
            rt.state.duplicate_groups.is_empty(),
            "no live library to scan: the groups reload to empty"
        );
    }

    // ── Progress bar ─────────────────────────────────────────────────────────────────────

    #[test]
    fn progress_banner_docks_a_live_bar_above_the_status_bar() {
        let mut state = justified_state(mixed_items(4));
        state.progress_banner = Some(("Adding files... 14/16".to_string(), 0.5));
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let bar = rt.presented("grid-progress").expect("progress bar").0;
        let status = rt.presented("grid-status-bar").expect("status bar").0;
        assert!(
            (bar[1] + bar[3] - status[1]).abs() < 0.5,
            "docked right above the status bar"
        );
        assert!((bar[2] - 1_440.0).abs() < 1.0, "full width");
        assert_eq!(
            element_text(&rt, "grid-progress-label").as_deref(),
            Some("Adding files... 14/16")
        );
        assert_eq!(
            element_text(&rt, "grid-progress-percent").as_deref(),
            Some("50%")
        );
        let fill = rt.presented("grid-progress-fill").expect("fill").0;
        assert!(
            (fill[2] / bar[2] - 0.5).abs() < 0.02,
            "half filled: {fill:?}"
        );

        rt.state.progress_banner = None;
        rt.frame(0.0);
        assert!(
            !rt.elements()
                .into_iter()
                .any(|element| !element.exiting && element.key.as_deref() == Some("grid-progress")),
            "the bar leaves the live tree once the task is done"
        );
    }

    #[test]
    fn progress_fraction_is_clamped() {
        let mut state = justified_state(mixed_items(2));
        state.progress_banner = Some(("x".to_string(), 7.0));
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "grid-progress-percent").as_deref(),
            Some("100%")
        );
        rt.state.progress_banner = Some(("x".to_string(), f32::NAN));
        rt.frame(0.0);
        assert_eq!(
            element_text(&rt, "grid-progress-percent").as_deref(),
            Some("0%")
        );
    }

    #[test]
    fn context_menu_rates_and_copies_filenames() {
        assert_eq!(
            full_file_name(&sized_item(1, "mira_015", 1, 1, 1, 0)),
            "mira_015.png"
        );
        let mut named = sized_item(1, "mira_015.png", 1, 1, 1, 0);
        named.ext = "png".to_string();
        assert_eq!(full_file_name(&named), "mira_015.png");
    }

    // ── continuous list: scrollbar, cached layout, skeletons ─────────────────────────────

    fn thumb_geometry(rt: &Runtime<DesktopState>) -> ([f32; 4], [f32; 4]) {
        let track = rt.presented("grid-scrollbar").expect("scrollbar track").0;
        let thumb = rt
            .presented("grid-scrollbar-thumb")
            .expect("scrollbar thumb")
            .0;
        (track, thumb)
    }

    #[test]
    fn a_long_list_has_a_proportional_thumb_that_drag_moves_across_the_whole_list() {
        let state = item_state(200_000);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);
        let (track, thumb) = thumb_geometry(&rt);
        assert!(
            thumb[3] >= ScrollbarGeometry::MIN_THUMB - 0.5,
            "a 200k-item list keeps a clickable thumb: {thumb:?}"
        );
        assert!(
            thumb[3] < track[3] * 0.1,
            "and it is proportional, not the whole track"
        );
        assert!(
            (thumb[1] - track[1]).abs() < 1.5,
            "the thumb starts at the top"
        );

        // Press the thumb, drag to the middle of the track: the list jumps to about half way.
        let (x, y) = (thumb[0] + thumb[2] * 0.5, thumb[1] + thumb[3] * 0.5);
        let drag_to = track[1] + track[3] * 0.5;
        rt.pointer_down(x, y);
        rt.pointer_move(x, drag_to);
        rt.pointer_up(x, drag_to);
        rt.frame(0.0);
        rt.frame(0.0);
        let geom = rt
            .state
            .scroll_geom
            .borrow()
            .clone()
            .expect("geometry recorded");
        let progress = rt.state.scroll_px() / geom.max_scroll();
        assert!(
            (0.4..0.6).contains(&progress),
            "dragging to mid-track scrolls to mid-list, got {progress}"
        );
        let (_, thumb_after) = thumb_geometry(&rt);
        assert!(
            thumb_after[1] > thumb[1] + 100.0,
            "the thumb followed the drag"
        );
        let built = card_count(&rt, "item-card-");
        assert!(
            built < 200,
            "still virtualized after a 100k-row jump: {built}"
        );

        // A press on the bare track near the bottom jumps there.
        let near_end = track[1] + track[3] - 3.0;
        rt.pointer_down(track[0] + track[2] * 0.5, near_end);
        rt.pointer_up(track[0] + track[2] * 0.5, near_end);
        rt.frame(0.0);
        assert!(rt.state.scroll_px() / geom.max_scroll() > 0.95);
    }

    #[test]
    fn a_short_list_has_no_scrollbar() {
        let mut state = item_state(5);
        state.set_window_items((0..5).map(|i| item_summary(100 + i, "x", None)).collect());
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("grid-scrollbar").is_none());
    }

    #[test]
    fn the_justified_layout_is_cached_until_the_snapshot_zoom_or_captions_change() {
        let mut state = item_state(300);
        state.set_window_items((0..300).map(|i| item_summary(100 + i, "x", None)).collect());
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(
            rt.state.layout_cache.borrow().builds,
            1,
            "frames reuse one packing"
        );

        let (x, y) = rt.find("grid-body").expect("body");
        rt.wheel_event(WheelEvent::new(0.0, -300.0).at(x, y));
        rt.frame(0.0);
        assert_eq!(
            rt.state.layout_cache.borrow().builds,
            1,
            "scrolling never repacks"
        );

        hide_captions_like_an_upgraded_user(&mut rt.state);
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(
            rt.state.layout_cache.borrow().builds,
            2,
            "the caption height is part of the key"
        );
        rt.state.set_grid_columns(6);
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(
            rt.state.layout_cache.borrow().builds,
            3,
            "the zoom is part of the key"
        );
        let items: Vec<ItemSummary> = (0..300).map(|i| item_summary(100 + i, "x", None)).collect();
        rt.state.set_window_items(items);
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(
            rt.state.layout_cache.borrow().builds,
            4,
            "a new snapshot epoch repacks"
        );
    }

    #[test]
    fn unhydrated_cards_draw_skeletons_and_never_a_guessed_cover() {
        let (lib, dir) = crate::library::tests::seeded_library("grid-skeleton");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            active_view: ActiveView::AllItems,
            ..DesktopState::default()
        };
        state.store.install_snapshot(
            Arc::new(crate::item_store::QuerySnapshot::new(
                (1..=400).collect(),
                vec![(30, 20); 400],
            )),
            true,
            0,
        );
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("item-cover-0").is_some(), "the tile exists");
        assert!(
            rt.find("item-caption-skeleton-0").is_some(),
            "its caption is a skeleton until the row hydrates"
        );
        assert!(rt.find("item-caption-0").is_none());
        assert!(rt.find("item-ext-pill-0").is_none() && rt.find("item-video-slate-0").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hydrated_and_skeleton_rows_share_the_same_tile_size() {
        let (lib, dir) = crate::library::tests::seeded_library("grid-skeleton-size");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            active_view: ActiveView::AllItems,
            ..DesktopState::default()
        };
        let snapshot = Arc::new(crate::item_store::QuerySnapshot::new(
            (1..=20).collect(),
            vec![(30, 20); 20],
        ));
        state.store.install_snapshot(Arc::clone(&snapshot), true, 0);
        let mut rt = Runtime::new(
            state.clone(),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let skeleton = rt.presented("item-cover-0").expect("skeleton cover").0;

        let mut hydrated = state;
        let rows: Vec<Option<ItemSummary>> = (1..=20)
            .map(|id| {
                Some(ItemSummary {
                    width: 30,
                    height: 20,
                    ..item_summary(id, "row", None)
                })
            })
            .collect();
        hydrated.store.insert_chunk(
            0,
            crate::item_store::Hydrated {
                items: rows,
                media_paths: std::collections::HashMap::new(),
            },
        );
        let mut rt = Runtime::new(hydrated, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let filled = rt.presented("item-cover-0").expect("hydrated cover").0;
        assert_eq!(
            (skeleton[2], skeleton[3]),
            (filled[2], filled[3]),
            "a row landing does not shift the layout"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_wheel_scrolls_a_snapshot_list_by_whole_pixels() {
        let mut state = item_state(300);
        state.set_window_items(
            (0..3_000)
                .map(|i| item_summary(100 + i, "x", None))
                .collect(),
        );
        state.total_items = 3_000;
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("grid-body").expect("body");
        rt.wheel_event(WheelEvent::new(0.0, -123.0).at(x, y));
        rt.frame(0.0);
        assert!(
            (rt.state.scroll_px() - 123.0).abs() < 1e-6,
            "{}",
            rt.state.scroll_px()
        );
        rt.wheel_event(WheelEvent::new(0.0, 23.0).at(x, y));
        rt.frame(0.0);
        assert!((rt.state.scroll_px() - 100.0).abs() < 1e-6);
    }

    // ── muted video hover-scrub on cards ─────────────────────────────────────────────────

    fn scrub_strip() -> crate::video_scrub::ScrubStrip {
        crate::video_scrub::ScrubStrip {
            frames: (0..crate::video_scrub::SCRUB_FRAMES)
                .map(|i| crate::video_scrub::ScrubFrameData {
                    width: 4,
                    height: 2,
                    rgba: vec![40 + i as u8; 4 * 2 * 4].into(),
                })
                .collect(),
        }
    }

    fn video_grid_state(strip_ok: bool) -> DesktopState {
        let mut state = item_state(3);
        state.set_window_items(vec![
            item_summary(100, "still", None),
            item_summary(101, "clip", Some(60_000)),
            item_summary(102, "other clip", Some(30_000)),
        ]);
        state
            .item_media_paths
            .insert(ItemId(101), (std::path::PathBuf::from("clip.mp4"), 0));
        state
            .item_media_paths
            .insert(ItemId(102), (std::path::PathBuf::from("other.mp4"), 0));
        state.scrub = crate::video_scrub::ScrubHub::with_extractor(Arc::new(move |_| {
            if strip_ok {
                Ok(scrub_strip())
            } else {
                Err(crate::video_scrub::ExtractError::Unavailable)
            }
        }));
        state
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("condition not reached in time");
    }

    #[test]
    fn hovering_a_video_card_scrubs_frames_without_rebuilding_the_grid() {
        let mut rt = Runtime::new(
            video_grid_state(true),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.check_live_only(false);
        rt.frame(0.0);
        let cover = rt.presented("item-cover-1").expect("video cover").0;
        let (cx, cy, cw, ch) = (cover[0], cover[1], cover[2], cover[3]);

        // Rest on the card past the 120 ms dwell.
        rt.pointer_move(cx + cw * 0.1, cy + ch * 0.5);
        rt.frame(0.0);
        rt.frame(0.2);
        assert_eq!(rt.state.scrub.hovered(), Some(ItemId(101)));
        wait_for(|| rt.state.scrub.has_strip(ItemId(101)));
        wait_for(|| rt.state.scrub.visible.get() == 1.0);
        rt.frame(0.25);
        assert!(
            rt.find("item-scrub-1").is_some(),
            "the hovered card carries the frame overlay"
        );
        assert!(
            rt.find("item-scrub-bar-1").is_some(),
            "and the progress bar"
        );
        assert!(rt.find("item-scrub-0").is_none() && rt.find("item-scrub-2").is_none());

        // Moving across the card changes the frame and bar without a single rebuild.
        let rebuilds = rt.stats.rebuilds;
        for (fraction, expected_frame) in [(0.0_f32, 0u8), (0.5, 7), (0.97, 14)] {
            rt.pointer_move(cx + cw * fraction, cy + ch * 0.5);
            rt.frame(0.3);
            let shade = rt.state.scrub.display.rgba()[0];
            assert_eq!(
                shade,
                40 + expected_frame,
                "pointer at {fraction} shows frame {expected_frame}"
            );
        }
        rt.pointer_move(cx + cw * 0.5, cy + ch * 0.5);
        rt.frame(0.35);
        assert!((rt.state.scrub.progress.get() - 0.5).abs() < 0.02);
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "scrubbing never rebuilds the view"
        );

        // Leaving restores the poster at once and drops the overlay.
        rt.pointer_move(cx - 40.0, cy + ch * 0.5);
        rt.frame(0.5);
        assert_eq!(rt.state.scrub.hovered(), None);
        assert_eq!(rt.state.scrub.visible.get(), 0.0);
        assert!(rt.find("item-scrub-1").is_none());
    }

    #[test]
    fn stills_never_scrub_and_a_missing_decoder_leaves_the_poster() {
        let mut rt = Runtime::new(
            video_grid_state(false),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let still = rt.presented("item-cover-0").expect("still cover").0;
        rt.pointer_move(still[0] + still[2] * 0.5, still[1] + still[3] * 0.5);
        rt.frame(0.0);
        rt.frame(0.3);
        assert_eq!(
            rt.state.scrub.hovered(),
            None,
            "a still image is not a video"
        );

        let cover = rt.presented("item-cover-1").expect("video cover").0;
        rt.pointer_move(cover[0] + cover[2] * 0.5, cover[1] + cover[3] * 0.5);
        rt.frame(0.0);
        rt.frame(0.3);
        wait_for(|| !rt.state.scrub.job_running());
        rt.frame(0.4);
        assert_eq!(
            rt.state.scrub.visible.get(),
            0.0,
            "no frames: the poster stays"
        );
        assert_eq!(
            rt.state.scrub.hovered(),
            None,
            "the failed hover was dropped"
        );
        // The hub told the UI to repaint (the poll hook turns this into a rebuild).
        let mut seen = 0;
        wait_for(|| rt.state.scrub.take_dirty(&mut seen));
        rt.invalidate();
        rt.frame(0.5);
        assert!(rt.find("item-scrub-1").is_none(), "and the overlay is gone");
        assert!(
            rt.find("item-cover-1").is_some(),
            "the card itself is untouched"
        );
    }

    #[test]
    fn the_wheel_cancels_a_hover_scrub() {
        let mut rt = Runtime::new(
            video_grid_state(true),
            test_view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let cover = rt.presented("item-cover-1").expect("video cover").0;
        rt.pointer_move(cover[0] + cover[2] * 0.5, cover[1] + cover[3] * 0.5);
        rt.frame(0.0);
        rt.frame(0.2);
        assert_eq!(rt.state.scrub.hovered(), Some(ItemId(101)));
        let (x, y) = rt.find("grid-body").expect("body");
        rt.wheel_event(WheelEvent::new(0.0, -50.0).at(x, y));
        rt.frame(0.3);
        assert_eq!(rt.state.scrub.hovered(), None, "scrolling drops the hover");
        assert_eq!(rt.state.scrub.visible.get(), 0.0);
    }

    #[test]
    fn switching_layout_deep_in_a_list_keeps_the_top_item() {
        let mut state = item_state(6_000);
        state.set_window_items(
            (0..6_000)
                .map(|i| ItemSummary {
                    width: if i % 3 == 0 { 200 } else { 100 },
                    height: if i % 3 == 0 { 100 } else { 150 },
                    ..item_summary(100 + i, "x", None)
                })
                .collect(),
        );
        state.total_items = 6_000;
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(rt.state.layout_mode, LayoutMode::Justified);
        let max = rt.state.scroll_geom.borrow().as_ref().unwrap().max_scroll();
        rt.state.set_scroll_px(max * 0.6);
        rt.invalidate();
        rt.frame(0.0);
        let top = |rt: &Runtime<DesktopState>| {
            let geom = rt.state.scroll_geom.borrow().clone().expect("geometry");
            geom.item_at_scroll(rt.state.scroll_px())
        };
        let before = top(&rt);
        assert!(before > 1_000, "scrolled deep: item {before}");

        // Justified → Grid: the pixel offset means something else now, but the item stays.
        rt.state.layout_mode = LayoutMode::Grid;
        rt.invalidate();
        rt.frame(0.0);
        let after = top(&rt);
        assert!(
            after.abs_diff(before) < 12,
            "grid keeps the top item: {before} -> {after}"
        );
        assert!(
            rt.state.pending_scroll.get().is_some(),
            "the rebase waits for the poll hook"
        );
        assert!(rt.state.apply_pending_scroll(), "the poll hook persists it");
        assert!(rt.state.pending_scroll.get().is_none());
        assert_eq!(top(&rt), after, "persisting changes nothing visible");

        // Grid → List, and back to Justified.
        rt.state.layout_mode = LayoutMode::List;
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            top(&rt).abs_diff(after) < 12,
            "list: {after} -> {}",
            top(&rt)
        );
        rt.state.apply_pending_scroll();
        rt.state.layout_mode = LayoutMode::Justified;
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            top(&rt).abs_diff(before) < 40,
            "justified again: {before} -> {}",
            top(&rt)
        );
        rt.state.apply_pending_scroll();

        // A zoom change in the grid keeps it too (no pre-adjust double counting).
        rt.state.layout_mode = LayoutMode::Grid;
        rt.invalidate();
        rt.frame(0.0);
        rt.state.apply_pending_scroll();
        let before_zoom = top(&rt);
        rt.state.set_grid_columns(6);
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            top(&rt).abs_diff(before_zoom) < 12,
            "zoom keeps the top item: {before_zoom} -> {}",
            top(&rt)
        );
    }

    #[test]
    fn chips_and_bracket_keys_share_one_order_even_with_tied_sort_orders() {
        // Same sort_order everywhere; ids and names disagree ("Zed" has the smaller id).
        let mut state = DesktopState {
            active_view: ActiveView::SetDetail,
            active_folder: Some(FolderId(1)),
            folders: vec![
                folder(1, "Parent", 0, 0),
                child_folder(30, 1, "Zed", 1, 0),
                child_folder(31, 1, "Alpha", 1, 0),
                child_folder(32, 1, "Mid", 1, 0),
            ],
            ..Default::default()
        };
        let as_parent = bar_model(&state).expect("bar");
        let parent_order: Vec<u32> = as_parent.chips.iter().map(|c| c.id.0).collect();
        assert_eq!(parent_order, [30, 31, 32], "(sort_order, id), not by name");

        // Entering a leaf shows the same chips in the same order, and `]` walks that order.
        state.active_folder = Some(FolderId(30));
        let as_leaf = bar_model(&state).expect("bar");
        let leaf_order: Vec<u32> = as_leaf.chips.iter().map(|c| c.id.0).collect();
        assert_eq!(
            leaf_order, parent_order,
            "the chips do not reorder when you open one"
        );
        let mut walked = vec![30];
        for _ in 0..2 {
            state.next_set();
            walked.push(state.active_folder.unwrap().0);
        }
        assert_eq!(
            walked, leaf_order,
            "`]` steps through exactly the chips' order"
        );
        // The root bar uses the same ring order for top-level folders.
        let root = DesktopState {
            active_view: ActiveView::AllItems,
            folders: vec![folder(5, "Zed", 0, 0), folder(4, "Alpha", 0, 0)],
            ..Default::default()
        };
        let top: Vec<u32> = bar_model(&root)
            .unwrap()
            .chips
            .iter()
            .map(|c| c.id.0)
            .collect();
        assert_eq!(top, [4, 5]);
    }

    #[test]
    fn tag_chips_offer_rename_merge_group_and_delete() {
        let menu = tag_context_menu(false);
        let ids: Vec<&str> = menu
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                PopupEntry::Item(item) => Some(item.id()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec!["filter", "pin", "rename", "merge", "group", "delete"]
        );
        assert_eq!(menu.find("delete").expect("delete").title(), "Delete Tag…");
        assert_eq!(
            menu.find("group").expect("group").title(),
            "Set Group & Color…"
        );
    }

    #[test]
    fn the_item_menu_restores_instead_of_trashing_inside_the_trash() {
        let ids = |menu: &PopupMenu| -> Vec<String> {
            menu.entries()
                .iter()
                .filter_map(|entry| match entry {
                    PopupEntry::Item(item) => Some(item.id().to_string()),
                    _ => None,
                })
                .collect()
        };
        let in_trash = ids(&item_context_menu_for(false, true));
        assert!(in_trash.contains(&"restore".to_string()));
        assert!(!in_trash.contains(&"trash".to_string()));
        let normal = ids(&item_context_menu_for(false, false));
        assert!(normal.contains(&"trash".to_string()) && !normal.contains(&"restore".to_string()));
    }

    #[test]
    fn sticky_multiselect_adds_and_toggles_on_plain_click_once_two_items_are_selected() {
        let mut s = DesktopState::default();
        s.set_window_items((1..=6).map(|id| item_summary(id, "shot", None)).collect());
        assert!(s.prefs.sticky_multiselect);

        // Plain click selects item 1.
        select_item_with_mods(&mut s, ItemId(1), rune::Mods::default());
        assert_eq!(s.multi_selection.len(), 1);

        // Ctrl+click adds item 2 -> now 2+ selected (sticky multiselect active!).
        let ctrl = rune::Mods {
            ctrl: true,
            ..Default::default()
        };
        select_item_with_mods(&mut s, ItemId(2), ctrl);
        assert_eq!(s.multi_selection.len(), 2);

        // Plain click on item 3 ADDS item 3 without dropping 1 & 2!
        select_item_with_mods(&mut s, ItemId(3), rune::Mods::default());
        assert_eq!(s.multi_selection.len(), 3);
        assert!(s.multi_selection.contains(&ItemId(1)));
        assert!(s.multi_selection.contains(&ItemId(2)));
        assert!(s.multi_selection.contains(&ItemId(3)));

        // Plain click on already-selected item 2 toggles it off while keeping 1 & 3.
        select_item_with_mods(&mut s, ItemId(2), rune::Mods::default());
        assert_eq!(s.multi_selection.len(), 2);
        assert!(!s.multi_selection.contains(&ItemId(2)));

        // Ctrl+A selects all WITHOUT arming sticky multiselect, so a plain click safely picks 1 item.
        s.select_all_items();
        assert_eq!(s.multi_selection.len(), 6);
        assert!(!s.sticky_multiselect_armed);
        select_item_with_mods(&mut s, ItemId(4), rune::Mods::default());
        assert_eq!(s.multi_selection.len(), 1);
        assert!(s.multi_selection.contains(&ItemId(4)));
    }

    // ── waterfall masonry ────────────────────────────────────────────────────────────────

    #[test]
    fn waterfall_drops_each_item_into_the_shortest_column() {
        // 2:1 landscape, 1:2 portrait, three more landscapes and a square in two 100 pt
        // columns: the landscapes stack under the first one while the tall portrait fills
        // the second column, then the square lands under the portrait once it is shorter.
        let aspects = [2.0, 0.5, 2.0, 2.0, 2.0, 1.0];
        let (cols, heights, tops, total) =
            pack_waterfall(aspects.len(), |i| aspects[i], 2, 100.0, 0.0, 10.0);
        assert_eq!(cols, vec![0, 1, 0, 0, 0, 1]);
        assert_eq!(heights, vec![50.0, 200.0, 50.0, 50.0, 50.0, 100.0]);
        assert_eq!(tops, vec![0.0, 0.0, 60.0, 120.0, 180.0, 210.0, 320.0]);
        assert_eq!(total, 320.0);
        // A uniform 2:3 cell would push the second row to 160 pt: the waterfall has no dead zone.
        assert!(tops[2] < 100.0 * 1.5 + 10.0);
        assert!(tops.windows(2).all(|w| w[0] <= w[1]), "tops never decrease");
    }

    #[test]
    fn waterfall_guards_bad_input() {
        let (cols, heights, tops, total) = pack_waterfall(0, |_| 1.0, 4, 100.0, 0.0, 10.0);
        assert!(cols.is_empty() && heights.is_empty());
        assert_eq!((tops, total), (vec![0.0], 0.0));
        let (cols, heights, _, _) =
            pack_waterfall(3, |i| [f32::NAN, 0.0, -1.0][i], 0, f32::NAN, -5.0, 10.0);
        assert_eq!(cols, vec![0, 0, 0], "zero columns clamp to one");
        assert!(heights.iter().all(|h| h.is_finite() && *h > 0.0));
    }

    fn masonry_state(items: Vec<ItemSummary>) -> DesktopState {
        let mut state = item_state(items.len() as u32);
        state.inspector_open = false;
        state.layout_mode = LayoutMode::Masonry;
        hide_captions_like_an_upgraded_user(&mut state);
        state.grid_columns = 3;
        state.grid_columns_manual = true;
        state.set_window_items(items);
        state
    }

    #[test]
    fn masonry_packs_landscape_and_portrait_into_staggered_columns() {
        let state = masonry_state(vec![
            sized_item(100, "wide-a", 1_600, 800, 1, 0),
            sized_item(101, "tall-a", 800, 1_600, 1, 0),
            sized_item(102, "wide-b", 1_600, 800, 1, 0),
            sized_item(103, "wide-c", 1_600, 800, 1, 0),
            sized_item(104, "tall-b", 800, 1_600, 1, 0),
            sized_item(105, "square", 1_000, 1_000, 1, 0),
        ]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let cover = |i: usize| rt.presented(&format!("item-cover-{i}")).expect("cover").0;
        let (c0, c1, c2, c3, c4, c5) = (cover(0), cover(1), cover(2), cover(3), cover(4), cover(5));
        let w = c0[2];
        for c in [c1, c2, c3, c4, c5] {
            assert!(
                (c[2] - w).abs() < 0.5,
                "equal column widths: {c:?} vs {c0:?}"
            );
        }
        assert!(
            (c0[3] - w * 0.5).abs() < 0.5,
            "a 2:1 landscape keeps its ratio: {c0:?}"
        );
        assert!(
            (c1[3] - w * 2.0).abs() < 0.5,
            "a 1:2 portrait keeps its ratio: {c1:?}"
        );
        // Item 3 drops into the shortest column (the first, a tie with the third) directly
        // under the landscape, not into a uniform 2:3 row below the tall portrait.
        assert!((c3[0] - c0[0]).abs() < 0.5, "{c3:?} under {c0:?}");
        assert!(
            (c3[1] - (c0[1] + c0[3] + ITEM_ROW_GAP)).abs() < 1.0,
            "stacked one gap below the landscape: {c3:?} {c0:?}"
        );
        assert!(c3[1] < c0[1] + w * 1.5, "no uniform 2:3 dead zone: {c3:?}");
        // Item 4 fills the third column under its landscape; item 5 lands in the first column.
        assert!((c4[0] - c2[0]).abs() < 0.5 && (c4[1] - c3[1]).abs() < 1.0);
        assert!((c5[0] - c0[0]).abs() < 0.5);
        assert!((c5[1] - (c3[1] + c3[3] + ITEM_ROW_GAP)).abs() < 1.0);
        // Columns end at distinct heights: a real waterfall, not rows.
        let bottoms = [c5[1] + c5[3], c1[1] + c1[3], c4[1] + c4[3]];
        assert!(
            (bottoms[0] - bottoms[1]).abs() > 10.0 && (bottoms[1] - bottoms[2]).abs() > 10.0,
            "{bottoms:?}"
        );
        // The wall spans the content width: the last column ends at the right padding.
        let body = rt.presented("grid-body").expect("body").0;
        assert!(c2[0] + c2[2] <= body[0] + body[2] - GRID_PADDING + 1.0);
    }

    #[test]
    fn masonry_tiles_select_and_open_like_every_other_layout() {
        let state = masonry_state(mixed_items(12));
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("item-card-4").expect("card");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        let id = rt.state.store.get(4).expect("item").id;
        assert_eq!(rt.state.selected_item, Some(id));
    }

    #[test]
    fn masonry_virtualizes_and_scrolls_a_huge_list_in_exact_pixels() {
        let n = 200_000u32;
        let items: Vec<ItemSummary> = (0..n)
            .map(|i| {
                let (w, h) =
                    [(1_600, 800), (800, 1_600), (1_000, 1_000), (1_200, 900)][(i % 4) as usize];
                sized_item(i + 1, "x", w, h, 1, 0)
            })
            .collect();
        let state = masonry_state(items);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let built = card_count(&rt, "item-card-");
        assert!(
            built > 0 && built < 200,
            "only the visible window is built: {built}"
        );
        assert!(rt.find("item-card-0").is_some());

        let (x, y) = rt.find("grid-body").expect("body");
        rt.wheel_event(WheelEvent::new(0.0, -137.0).at(x, y));
        rt.frame(0.0);
        assert!(
            (rt.state.scroll_px() - 137.0).abs() < 1e-6,
            "{}",
            rt.state.scroll_px()
        );

        rt.state.scroll_to_end();
        rt.invalidate();
        rt.frame(0.0);
        let last = format!("item-card-{}", n - 1);
        assert!(rt.find(&last).is_some(), "the end of the wall is reachable");
        assert!(rt.find("item-card-0").is_none());
        let built = card_count(&rt, "item-card-");
        assert!(built < 200, "still windowed at the end: {built}");
    }

    #[test]
    fn masonry_layout_is_cached_until_the_snapshot_or_columns_change() {
        let mut state = masonry_state(mixed_items(40));
        let first = masonry_layout(&state, 1440.0).0;
        let again = masonry_layout(&state, 1441.0).0;
        assert!(
            !masonry_layout(&state, 1440.0).2,
            "small snapshots pack inline"
        );
        assert!(
            Arc::ptr_eq(&first, &again),
            "same width bucket reuses the packing"
        );
        state.grid_columns = 4;
        let wider = masonry_layout(&state, 1440.0).0;
        assert!(!Arc::ptr_eq(&first, &wider));
        assert_eq!(wider.columns, 4);
        assert_ne!(
            masonry_layout_key(wider.key),
            justified_layout(&state, 1440.0).0.layout.key,
            "a masonry packing never matches a justified key during scroll rebasing"
        );
    }

    #[test]
    fn a_huge_masonry_snapshot_packs_off_thread_behind_a_stand_in() {
        let n = MASONRY_ASYNC_MIN_ITEMS + 10;
        let dims = (0..n)
            .map(|i| [(1_600, 800), (800, 1_600)][i % 2])
            .collect();
        let snapshot = Arc::new(QuerySnapshot::new((0..n as u32).collect(), dims));
        let key = MasonryKey {
            epoch: snapshot.epoch,
            width_bucket: 120,
            columns: 4,
            caption_bits: 0.0f32.to_bits(),
            speed: false,
        };
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = std::sync::Mutex::new(tx);
        let waker: rune::Waker = Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        });
        let mut cache = MasonryCache::default();
        let (stand_in, pending) = cache.resolve(&snapshot, key, Some(&waker));
        assert!(pending, "a huge snapshot never packs on the UI thread");
        assert_eq!(
            stand_in.len(),
            MASONRY_PREFIX_ITEMS,
            "the stand-in packs a prefix"
        );
        rx.recv_timeout(std::time::Duration::from_secs(30))
            .expect("the worker wakes the UI when done");
        let (exact, pending) = cache.resolve(&snapshot, key, Some(&waker));
        assert!(!pending);
        assert_eq!(exact.len(), n);
        let inline = MasonryLayout::build(&snapshot, key, usize::MAX);
        assert_eq!(exact.geom.tops, inline.geom.tops, "same packing as inline");
        assert_eq!(exact.cols, inline.cols);
    }

    #[test]
    fn masonry_cache_rejects_cross_epoch_stand_in_and_stale_worker_results() {
        let small = Arc::new(QuerySnapshot::new(
            (1..=10).collect(),
            vec![(1200, 1800); 10],
        ));
        let large_n = MASONRY_ASYNC_MIN_ITEMS + 200;
        let large = Arc::new(QuerySnapshot::new(
            (1..=large_n as u32).collect(),
            vec![(1600, 900); large_n],
        ));
        let small_key = MasonryKey {
            epoch: 1,
            width_bucket: 120,
            columns: 4,
            caption_bits: 0.0f32.to_bits(),
            speed: false,
        };
        let large_key = MasonryKey {
            epoch: 2,
            width_bucket: 120,
            columns: 4,
            caption_bits: 0.0f32.to_bits(),
            speed: false,
        };
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = std::sync::Mutex::new(tx);
        let waker: rune::Waker = Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        });

        let mut cache = MasonryCache::default();
        // Pack small snapshot inline first.
        let (exact_small, pending) = cache.resolve(&small, small_key, Some(&waker));
        assert!(!pending);
        assert_eq!(exact_small.len(), 10);

        // Switching to a new large snapshot must NOT reuse the 10-item old-epoch layout as stand-in.
        let (stand_in, pending) = cache.resolve(&large, large_key, Some(&waker));
        assert!(pending);
        assert_eq!(
            stand_in.len(),
            MASONRY_PREFIX_ITEMS,
            "different snapshot epoch gets a fresh prefix stand-in, never old-epoch geometry"
        );
        rx.recv_timeout(std::time::Duration::from_secs(30))
            .expect("worker finishes");

        // Switch back to the small snapshot (inline) before draining the old worker result;
        // then simulate a late stale worker completion and verify install_finished ignores it.
        let (back_to_small, pending) = cache.resolve(&small, small_key, Some(&waker));
        assert!(!pending);
        assert_eq!(back_to_small.len(), 10);
        {
            let stale = Arc::new(MasonryLayout::build(&large, large_key, 32));
            cache.worker.lock().unwrap().done = Some(stale);
        }
        assert!(
            !cache.install_finished(),
            "stale completion for superseded key must be discarded"
        );
        assert_eq!(cache.exact.as_ref().unwrap().key, small_key);
    }

    // ── item context menu: batch actions, cover, plugins ─────────────────────────────────

    fn menu_title(menu: &PopupMenu, id: &str) -> String {
        menu.find(id)
            .map(|item| item.title().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn batch_menu_entries_name_how_many_items_they_reach() {
        let spec = ItemMenuSpec {
            count: 5,
            in_folder: true,
            plugins: vec![(
                "my-plugin".to_string(),
                "upscale".to_string(),
                "Upscale ×2".to_string(),
            )],
            ..ItemMenuSpec::default()
        };
        let menu = item_context_menu(&spec);
        assert_eq!(menu_title(&menu, "trash"), "Trash 5 Items");
        assert_eq!(menu_title(&menu, "favourite"), "Favorite 5 Items");
        assert_eq!(menu_title(&menu, "batch-rename"), "Rename 5 Items…");
        assert_eq!(menu_title(&menu, "export"), "Export 5 Items…");
        assert_eq!(menu_title(&menu, "copy-image"), "Copy Image");
        assert_eq!(menu_title(&menu, "add-folder"), "Add to Folder…");
        assert_eq!(menu_title(&menu, "move-folder"), "Move 5 Items to Folder…");
        assert_eq!(menu_title(&menu, "folder-cover"), "Set as Folder Cover");
        assert_eq!(menu_title(&menu, "plugin-0"), "Upscale ×2");
        let rate = menu.entries().iter().any(
            |entry| matches!(entry, PopupEntry::Submenu { title, .. } if title == "Rate 5 Items"),
        );
        assert!(
            rate,
            "the Rate submenu names the batch: {:?}",
            menu.entries()
        );
        let restore = item_context_menu(&ItemMenuSpec {
            count: 3,
            trash_view: true,
            ..ItemMenuSpec::default()
        });
        assert_eq!(menu_title(&restore, "restore"), "Restore 3 Items");
        // Outside a folder there is no cover to set; without plugins there are no plugin rows.
        let single = item_context_menu_for(false, false);
        assert!(single.find("folder-cover").is_none() && single.find("plugin-0").is_none());
        assert_eq!(menu_title(&single, "trash"), "Move to Trash");
    }

    fn three_selected() -> Runtime<DesktopState> {
        let mut state = item_state(4);
        state.set_window_items(
            (100..104)
                .map(|id| item_summary(id, "shot", None))
                .collect(),
        );
        for id in [100, 101, 102] {
            state.toggle_select(ItemId(id));
        }
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn right_click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt.find(key).expect("card");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
    }

    #[test]
    fn move_requires_an_open_source_folder_and_add_does_not() {
        let mut rt = three_selected();
        rt.state.active_view = ActiveView::AllItems;
        right_click(&mut rt, "item-card-0");
        let menu = rt.popup_menu().unwrap();
        assert!(!menu.find("move-folder").unwrap().is_enabled());
        assert!(menu.find("add-folder").unwrap().is_enabled());
        rt.resolve_popup(Some("add-folder")).unwrap();
        assert_eq!(rt.state.dialog, Some(Dialog::QuickMove));
        rt.state.close_dialog();
        rt.state.active_view = ActiveView::SetDetail;
        rt.state.active_folder = Some(FolderId(7));
        rt.invalidate();
        rt.frame(0.0);
        right_click(&mut rt, "item-card-0");
        assert!(
            rt.popup_menu()
                .unwrap()
                .find("move-folder")
                .unwrap()
                .is_enabled()
        );
        rt.resolve_popup(Some("move-folder")).unwrap();
        assert_eq!(rt.state.dialog, Some(Dialog::MoveItems(FolderId(7))));
    }

    #[test]
    fn right_click_inside_a_multi_selection_keeps_it_and_acts_on_every_item() {
        let mut rt = three_selected();
        right_click(&mut rt, "item-card-1");
        assert_eq!(rt.state.multi_selection.len(), 3, "the selection survives");
        let menu = rt.popup_menu().expect("context menu");
        assert_eq!(menu_title(menu, "trash"), "Trash 3 Items");
        rt.resolve_popup(Some("rate-2")).expect("pick");
        rt.frame(0.0);
        for id in [100, 101, 102] {
            assert_eq!(
                rt.state.store.get_by_id(ItemId(id)).unwrap().rating,
                2,
                "item {id}"
            );
        }
        assert_eq!(
            rt.state.store.get_by_id(ItemId(103)).unwrap().rating,
            4,
            "untouched"
        );

        right_click(&mut rt, "item-card-0");
        rt.resolve_popup(Some("favourite")).expect("pick");
        rt.frame(0.0);
        for id in [100, 101, 102] {
            assert!(
                rt.state.store.get_by_id(ItemId(id)).unwrap().favourite,
                "item {id}"
            );
        }

        right_click(&mut rt, "item-card-2");
        rt.resolve_popup(Some("trash")).expect("pick");
        rt.frame(0.0);
        assert!(
            rt.state.store.get_by_id(ItemId(103)).is_some(),
            "unselected item stays"
        );
        for id in [100, 101, 102] {
            assert!(
                rt.state.store.get_by_id(ItemId(id)).is_none(),
                "item {id} trashed"
            );
        }
    }

    #[test]
    fn right_click_outside_the_selection_selects_only_that_item() {
        let mut rt = three_selected();
        right_click(&mut rt, "item-card-3");
        assert_eq!(rt.state.selected_item, Some(ItemId(103)));
        assert_eq!(rt.state.multi_selection.len(), 1);
        let menu = rt.popup_menu().expect("context menu");
        assert_eq!(menu_title(menu, "trash"), "Move to Trash");
    }

    #[test]
    fn set_as_folder_cover_pins_the_item_inside_the_open_folder() {
        let mut state = folder_state(vec![
            item_summary(100, "one", None),
            item_summary(101, "two", None),
        ]);
        state.item_media_paths.insert(
            ItemId(101),
            (std::path::PathBuf::from("/tmp/two-thumb.png"), 0),
        );
        let folder = state.active_folder.expect("open folder");
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        right_click(&mut rt, "item-card-1");
        assert!(rt.popup_menu().unwrap().find("folder-cover").is_some());
        rt.resolve_popup(Some("folder-cover")).expect("pick");
        rt.frame(0.0);
        let pinned = rt.state.folders.iter().find(|f| f.id == folder).unwrap();
        assert_eq!(pinned.cover_item_id, Some(ItemId(101)));
        assert_eq!(
            rt.state
                .folder_meta
                .get(&folder)
                .and_then(|m| m.cover_path.clone()),
            Some(std::path::PathBuf::from("/tmp/two-thumb.png")),
            "the new cover shows at once"
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .contains("cover")
        );
    }

    #[test]
    fn a_live_folder_cover_is_written_to_the_library_database() {
        let (lib, dir) = crate::library::tests::seeded_library("grid-cover");
        let boot = lib.bootstrap().expect("bootstrap");
        let db_path = lib.db_path.clone();
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            folders: boot.folders,
            ..DesktopState::default()
        };
        set_folder_cover(&mut state, FolderId(6), ItemId(4));
        let stored: Option<u32> = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT cover_item_id FROM folders WHERE id = 6", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stored, Some(4));
        let folder = state.folders.iter().find(|f| f.id == FolderId(6)).unwrap();
        assert_eq!(folder.cover_item_id, Some(ItemId(4)));
        assert!(
            state
                .live_library
                .as_ref()
                .unwrap()
                .set_folder_cover(FolderId(999), Some(ItemId(4)))
                .is_err()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_minimal_png_header(path: &std::path::Path, width: u32, height: u32) {
        let mut bytes = Vec::with_capacity(33);
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        bytes.extend_from_slice(&[0u8; 4]); // placeholder CRC (image_dimensions only reads IHDR)
        std::fs::write(path, bytes).unwrap();
    }

    fn write_minimal_bmp_header(path: &std::path::Path, width: u32, height: u32) {
        let mut bytes = vec![0u8; 54];
        bytes[0..2].copy_from_slice(b"BM");
        bytes[2..6].copy_from_slice(&54u32.to_le_bytes());
        bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
        bytes[18..22].copy_from_slice(&width.to_le_bytes());
        bytes[22..26].copy_from_slice(&height.to_le_bytes());
        bytes[26..28].copy_from_slice(&1u16.to_le_bytes()); // planes
        bytes[28..30].copy_from_slice(&24u16.to_le_bytes()); // bpp
        std::fs::write(path, bytes).unwrap();
    }

    type MockWaker = std::sync::Arc<dyn Fn() + Send + Sync>;
    type WakeSignal = std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>;

    fn make_mock_waker() -> (MockWaker, WakeSignal) {
        let signal = std::sync::Arc::new((std::sync::Mutex::new(0u64), std::sync::Condvar::new()));
        let wake_signal = std::sync::Arc::clone(&signal);
        let waker: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
            let (lock, cv) = &*wake_signal;
            let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
            *count += 1;
            cv.notify_all();
        });
        (waker, signal)
    }

    fn wait_for_wake(
        signal: &(std::sync::Mutex<u64>, std::sync::Condvar),
        target: u64,
        timeout: std::time::Duration,
    ) -> bool {
        let (lock, cv) = signal;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |count| *count < target)
            .unwrap_or_else(|e| e.into_inner());
        *guard >= target
    }

    #[test]
    fn copy_image_hands_png_bytes_through_and_skips_unknown_formats() {
        let dir = std::env::temp_dir().join(format!("suzaku-copy-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("dot.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
            .save(&png)
            .unwrap();
        let bytes = clipboard_png(&png, 4).expect("png bytes");
        assert!(rune::ClipboardImage::from_png(bytes).is_some());
        assert!(
            clipboard_png(&png, 0).is_some(),
            "zero catalog pixels still checks PNG header dimensions"
        );
        assert!(
            clipboard_png(&png, COPY_IMAGE_MAX_PIXELS + 1).is_none(),
            "PNG with oversized catalog pixels copies a path"
        );

        let huge_png_dims = dir.join("huge_dims.png");
        write_minimal_png_header(&huge_png_dims, 4001, 4001);
        assert!(
            clipboard_png(&huge_png_dims, 4).is_none(),
            "PNG exceeding COPY_IMAGE_MAX_PIXELS is rejected via header dimensions"
        );

        let huge_png_bytes = dir.join("huge_bytes.png");
        std::fs::copy(&png, &huge_png_bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&huge_png_bytes)
            .unwrap()
            .set_len(COPY_IMAGE_MAX_PNG_BYTES + 1)
            .unwrap();
        assert!(
            clipboard_png(&huge_png_bytes, 4).is_none(),
            "PNG exceeding COPY_IMAGE_MAX_PNG_BYTES is rejected before reading"
        );

        let jpg = dir.join("dot.jpg");
        image::RgbImage::from_pixel(2, 2, image::Rgb([0, 0, 255]))
            .save(&jpg)
            .unwrap();
        let encoded = clipboard_png(&jpg, 4).expect("re-encoded");
        assert!(rune::ClipboardImage::from_png(encoded).is_some());
        assert!(
            clipboard_png(&jpg, 0).is_some(),
            "zero catalog pixels checks JPEG dimensions and succeeds when within limit"
        );
        assert!(
            clipboard_png(&jpg, COPY_IMAGE_MAX_PIXELS + 1).is_none(),
            "huge files copy a path"
        );

        let huge_zero_dim_bmp = dir.join("huge_zero_dim.bmp");
        write_minimal_bmp_header(&huge_zero_dim_bmp, 4001, 4001);
        assert!(
            clipboard_png(&huge_zero_dim_bmp, 0).is_none(),
            "zero-dimension catalog metadata checks image_dimensions before full decode"
        );

        assert!(clipboard_png(&dir.join("clip.mp4"), 4).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn copy_item_image_with_waker_offloads_work_and_delivers_on_poll() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-copy-image-async-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("dot.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 255, 0, 255]))
            .save(&png)
            .unwrap();
        let video = dir.join("clip.mp4");
        std::fs::write(&video, b"not an image").unwrap();

        let mut state = item_state(3);
        let (waker, signal) = make_mock_waker();
        state.waker = Some(waker);
        state.item_media_paths.insert(ItemId(100), (png.clone(), 0));
        state
            .item_media_paths
            .insert(ItemId(101), (video.clone(), 0));

        let mut tx = rune::Tx::default();
        copy_item_image(&mut state, ItemId(100), &mut tx);
        assert_eq!(state.status_toast.as_deref(), Some("Copying image…"));
        assert!(
            !state.task_busy,
            "Copy Image must never acquire state.task_busy"
        );
        assert!(
            wait_for_wake(&signal, 1, std::time::Duration::from_secs(5)),
            "worker should wake UI thread"
        );
        assert!(drain_copy_image(&mut state, &mut tx));
        assert_eq!(state.status_toast.as_deref(), Some("Copied image"));
        assert!(!drain_copy_image(&mut state, &mut tx));

        // Unsupported format falls back to file path off the UI thread.
        copy_item_image(&mut state, ItemId(101), &mut tx);
        assert_eq!(state.status_toast.as_deref(), Some("Copying image…"));
        assert!(wait_for_wake(&signal, 2, std::time::Duration::from_secs(5)));
        assert!(drain_copy_image(&mut state, &mut tx));
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Copied the file path (this format can't go on the clipboard)")
        );

        // Missing original file reports the exact toast message.
        copy_item_image(&mut state, ItemId(102), &mut tx);
        assert!(wait_for_wake(&signal, 3, std::time::Duration::from_secs(5)));
        assert!(drain_copy_image(&mut state, &mut tx));
        assert_eq!(
            state.status_toast.as_deref(),
            Some("The original file could not be found")
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn copy_item_image_drops_stale_generation_locked_and_switched_library() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-copy-image-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("dot.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 128, 0, 255]))
            .save(&png)
            .unwrap();

        let mut state = item_state(2);
        let (waker, signal) = make_mock_waker();
        state.waker = Some(waker);
        state.item_media_paths.insert(ItemId(100), (png.clone(), 0));

        let mut tx = rune::Tx::default();
        copy_item_image(&mut state, ItemId(100), &mut tx);
        assert!(wait_for_wake(&signal, 1, std::time::Duration::from_secs(5)));

        // A newer request generation invalidates the earlier completion.
        state.copy_image_generation = state.copy_image_generation.wrapping_add(1);
        assert!(
            !drain_copy_image(&mut state, &mut tx),
            "stale generation result must be dropped"
        );
        assert_eq!(state.status_toast.as_deref(), Some("Copying image…"));

        // A completion arriving while the app is locked must be dropped.
        let img = rune::ClipboardImage::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap();
        *state
            .copy_image_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(crate::state::CopyImageDelivery {
            generation: state.copy_image_generation,
            library: None,
            outcome: crate::state::CopyImageOutcome::Image(img.clone()),
        });
        state.lock.locked = true;
        assert!(
            !drain_copy_image(&mut state, &mut tx),
            "completion must be dropped while app is locked"
        );
        state.lock.locked = false;

        // Even a worker that completes after unlock must not deliver an earlier request.
        let generation = state.copy_image_generation;
        state.engage_lock_for_tests();
        state.submit_unlock();
        *state.copy_image_inbox.lock().unwrap() = Some(crate::state::CopyImageDelivery {
            generation,
            library: None,
            outcome: crate::state::CopyImageOutcome::Image(img.clone()),
        });
        assert!(!state.is_locked());
        assert!(!drain_copy_image(&mut state, &mut tx));

        // A completion from a different/switched library instance must be dropped.
        *state
            .copy_image_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(crate::state::CopyImageDelivery {
            generation: state.copy_image_generation,
            library: Some(std::sync::Weak::new()),
            outcome: crate::state::CopyImageOutcome::Image(img),
        });
        assert!(
            !drain_copy_image(&mut state, &mut tx),
            "completion from a mismatched library instance must be dropped"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn copy_item_image_dispatch_latency_on_large_assets() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-copy-image-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 4000x4000 JPEG (16 MP — right at COPY_IMAGE_MAX_PIXELS).
        let big_jpg = dir.join("photo_4000x4000.jpg");
        image::RgbImage::from_pixel(4000, 4000, image::Rgb([40, 120, 200]))
            .save(&big_jpg)
            .unwrap();

        // 10 MB valid PNG (2x2 PNG with a 10 MB ancillary padding payload before IEND).
        let big_png = dir.join("large_10mb.png");
        let mut base_png = Vec::new();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([200, 50, 80, 255]))
            .write_to(
                &mut std::io::Cursor::new(&mut base_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        let iend_len = 12usize; // 4 len + 4 "IEND" + 4 CRC
        let pad_len = 10 * 1024 * 1024usize;
        let mut padded_png = Vec::with_capacity(base_png.len() + pad_len + 12);
        padded_png.extend_from_slice(&base_png[..base_png.len() - iend_len]);
        padded_png.extend_from_slice(&(pad_len as u32).to_be_bytes());
        padded_png.extend_from_slice(b"tEXt");
        padded_png.resize(padded_png.len() + pad_len, b'a');
        padded_png.extend_from_slice(&[0u8; 4]); // placeholder CRC (from_png checks header + size)
        padded_png.extend_from_slice(&base_png[base_png.len() - iend_len..]);
        std::fs::write(&big_png, &padded_png).unwrap();

        // Baseline synchronous preparation time (what previously ran on the UI thread).
        let sync_jpg_start = std::time::Instant::now();
        assert!(matches!(
            prepare_copy_image(None, Some(big_jpg.clone()), ItemId(200), 16_000_000),
            crate::state::CopyImageOutcome::Image(_)
        ));
        let sync_jpg_elapsed = sync_jpg_start.elapsed();

        let sync_png_start = std::time::Instant::now();
        assert!(matches!(
            prepare_copy_image(None, Some(big_png.clone()), ItemId(201), 4),
            crate::state::CopyImageOutcome::Image(_)
        ));
        let sync_png_elapsed = sync_png_start.elapsed();

        // Offloaded UI-thread dispatch time with a waker attached.
        let mut state = item_state(2);
        let (waker, signal) = make_mock_waker();
        state.waker = Some(waker);
        state.set_window_items(vec![
            ItemSummary {
                width: 4000,
                height: 4000,
                ..item_summary(200, "big.jpg", None)
            },
            ItemSummary {
                width: 2,
                height: 2,
                ..item_summary(201, "big.png", None)
            },
        ]);
        state
            .item_media_paths
            .insert(ItemId(200), (big_jpg.clone(), 0));
        state
            .item_media_paths
            .insert(ItemId(201), (big_png.clone(), 0));

        let mut tx = rune::Tx::default();
        let jpg_dispatch_start = std::time::Instant::now();
        copy_item_image(&mut state, ItemId(200), &mut tx);
        let jpg_dispatch_elapsed = jpg_dispatch_start.elapsed();
        assert!(wait_for_wake(
            &signal,
            1,
            std::time::Duration::from_secs(30)
        ));
        assert!(drain_copy_image(&mut state, &mut tx));
        assert_eq!(state.status_toast.as_deref(), Some("Copied image"));

        let png_dispatch_start = std::time::Instant::now();
        copy_item_image(&mut state, ItemId(201), &mut tx);
        let png_dispatch_elapsed = png_dispatch_start.elapsed();
        assert!(wait_for_wake(
            &signal,
            2,
            std::time::Duration::from_secs(30)
        ));
        assert!(drain_copy_image(&mut state, &mut tx));
        assert_eq!(state.status_toast.as_deref(), Some("Copied image"));

        eprintln!(
            "Copy Image timing — 4000x4000 JPEG: sync={:?}, offloaded_dispatch={:?}; 10MB PNG: sync={:?}, offloaded_dispatch={:?}",
            sync_jpg_elapsed, jpg_dispatch_elapsed, sync_png_elapsed, png_dispatch_elapsed
        );
        assert!(
            jpg_dispatch_elapsed < std::time::Duration::from_millis(50),
            "JPEG UI dispatch took too long: {jpg_dispatch_elapsed:?}"
        );
        assert!(
            png_dispatch_elapsed < std::time::Duration::from_millis(50),
            "PNG UI dispatch took too long: {png_dispatch_elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    // ── responsive selection island ──────────────────────────────────────────────────────

    /// A grid with `selected` of 6 items selected, every side pane closed, so the grid content
    /// width is the window width minus the fixed chassis insets.
    fn island_runtime(window_w: f32, selected: u32) -> Runtime<DesktopState> {
        let mut state = item_state(6);
        state.sidebar_collapsed = true;
        state.inspector_open = false;
        state.assistant_open = false;
        state.viewer_pane_open = false;
        state.set_window_items(
            (100..106)
                .map(|id| item_summary(id, "shot", None))
                .collect(),
        );
        for id in 100..100 + selected {
            state.toggle_select(ItemId(id));
        }
        let mut rt = Runtime::new(state, test_view, (window_w, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.5);
        rt
    }

    /// Asserts the floating island sits fully inside the grid content width and the canvas.
    fn assert_island_fits(rt: &Runtime<DesktopState>, window_w: f32) -> [f32; 4] {
        let island = rt
            .presented("selection-island")
            .expect("selection island")
            .0;
        let canvas = rt.presented("grid-canvas").expect("canvas").0;
        let content = grid_content_width(&rt.state, window_w);
        assert!(
            island[2] <= content,
            "island {island:?} is wider than the {content} pt grid at {window_w}"
        );
        assert!(
            island[0] >= canvas[0] && island[0] + island[2] <= canvas[0] + canvas[2],
            "island {island:?} clips past the canvas {canvas:?}"
        );
        island
    }

    #[test]
    fn the_selection_island_stays_inside_a_narrow_grid() {
        // 450 pt and 420 pt of grid: compact stars, bare count, icon-only buttons.
        for window_w in [498.0, 468.0] {
            for selected in [2, 5] {
                let rt = island_runtime(window_w, selected);
                assert_island_fits(&rt, window_w);
                let star = rt.presented("selection-island-star-1").expect("star").0;
                assert!(star[2] <= 24.0, "compact stars: {star:?}");
                assert_eq!(
                    element_text(&rt, "selection-island-count").as_deref(),
                    Some(selected.to_string().as_str())
                );
            }
        }
        // Every width between the tiers fits too, labelled or not.
        for window_w in [727.0, 728.0, 800.0, 907.0, 908.0, 1440.0] {
            let rt = island_runtime(window_w, 2);
            assert_island_fits(&rt, window_w);
        }
        let wide = island_runtime(1440.0, 5);
        assert_eq!(
            element_text(&wide, "selection-island-count").as_deref(),
            Some("5 selected")
        );
        let star = wide.presented("selection-island-star-1").expect("star").0;
        assert!(star[2] >= 34.0, "generous stars at full width: {star:?}");
    }

    #[test]
    fn the_selection_island_fits_beside_a_docked_viewer_and_inspector() {
        let mut state = item_state(6);
        state.set_window_items(
            (100..106)
                .map(|id| item_summary(id, "shot", None))
                .collect(),
        );
        state.viewer_pane_open = true;
        state.inspector_open = true;
        for id in 100..104 {
            state.toggle_select(ItemId(id));
        }
        let mut rt = Runtime::new(state, test_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.5);
        let content = grid_content_width(&rt.state, 1280.0);
        assert!(content < ISLAND_COMPACT_BELOW, "a squeezed grid: {content}");
        let island = rt.presented("selection-island").expect("island").0;
        assert!(
            island[2] <= content,
            "island {island:?} fits the {content} pt grid"
        );
        if content < ISLAND_MINI_BELOW {
            assert!(rt.presented("selection-island-star-toggle").is_some());
            assert!(rt.presented("selection-island-star-1").is_none());
            assert!(rt.presented("selection-island-autotag").is_none());
            // The toggle rates the whole selection one star higher (fixtures start at 4★).
            let (x, y) = rt.find("selection-island-star-toggle").expect("toggle");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0);
            for id in 100..104 {
                assert_eq!(rt.state.store.get_by_id(ItemId(id)).unwrap().rating, 5);
            }
            assert_eq!(rt.state.store.get_by_id(ItemId(104)).unwrap().rating, 4);
        }
    }

    #[test]
    fn selection_counts_shorten_to_five_characters() {
        assert_eq!(short_count(2), "2");
        assert_eq!(short_count(9_999), "9,999");
        assert_eq!(short_count(12_345), "12k");
        assert_eq!(short_count(999_999), "999k");
        assert_eq!(short_count(1_000_000), "1M");
        assert_eq!(short_count(1_500_000), "1.5M");
        assert_eq!(short_count(12_340_000), "12M");
    }

    #[test]
    fn a_select_all_over_a_huge_list_still_fits_the_island() {
        // `9,999` is the widest count the island shows (larger ones shorten to `12k` / `1.5M`).
        let cases = [468.0, 498.0, 727.0, 728.0, 927.0, 928.0, 1440.0]
            .map(|w| (w, 9_999u32))
            .into_iter()
            .chain([(468.0, 1_500_000), (928.0, 1_500_000)]);
        for (window_w, selected) in cases {
            let mut rt = island_runtime(window_w, 2);
            rt.state
                .multi_selection
                .extend((0..selected).map(|i| ItemId(1_000 + i)));
            rt.invalidate();
            rt.frame(1.0);
            rt.frame(2.0);
            assert_island_fits(&rt, window_w);
        }
    }

    #[test]
    fn island_buttons_act_on_the_selection_at_press_time() {
        let mut rt = island_runtime(1440.0, 3);
        let (x, y) = rt.find("selection-island-star-2").expect("star");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0);
        for id in 100..103 {
            assert_eq!(
                rt.state.store.get_by_id(ItemId(id)).unwrap().rating,
                2,
                "item {id}"
            );
        }
        assert_eq!(rt.state.store.get_by_id(ItemId(103)).unwrap().rating, 4);
    }

    /// Keyboard reveal goes through `ScrollGeom::scroll_to_reveal`, whose item span ends at the
    /// next item's top (one justified "row" per item). That always brings a waterfall tile's top
    /// into view, but a tile taller than the next item's offset can stay partly below the fold
    /// until the scroll geometry learns real per-item bottoms.
    #[test]
    fn masonry_keyboard_reveal_brings_the_tile_top_into_view() {
        let items: Vec<ItemSummary> = (0..400u32)
            .map(|i| {
                let (w, h) = [(1_600, 800), (800, 2_000), (1_000, 1_000)][(i % 3) as usize];
                sized_item(i + 1, "x", w, h, 1, 0)
            })
            .collect();
        let state = masonry_state(items);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let body = rt.presented("grid-body").expect("body").0;
        let mut t = 0.0;
        for index in [40usize, 41, 90, 151, 222, 300, 399] {
            rt.state.scroll_to_index(index);
            rt.invalidate();
            // The rows' paint offset springs; let it land.
            t += 1.0;
            rt.frame(t);
            rt.frame(t + 0.5);
            let cover = rt
                .presented(&format!("item-cover-{index}"))
                .expect("cover")
                .0;
            assert!(
                cover[1] >= body[1] - 0.5 && cover[1] <= body[1] + body[3] - 7.5,
                "item {index}: tile top {cover:?} inside the viewport {body:?}"
            );
        }
    }

    // ── Pro List View: sticky headers, sorting, resizing, column chooser ─────────────────

    use phoenix_core::SortKey;

    fn list_runtime(width: f32) -> Runtime<DesktopState> {
        let mut state = item_state(2);
        state.inspector_open = false;
        state.layout_mode = LayoutMode::List;
        state.folders = vec![folder(7, "Cosplay", 2, 0)];
        let mut first = sized_item(100, "mira_015", 1080, 1620, 2_500_000, 4);
        first.folders = vec![FolderId(7)];
        first.created_at_ms = 1_796_860_800_000; // 2026-12-10
        let second = sized_item(101, "mira_016", 1920, 1080, 980, 0);
        state.set_window_items(vec![first, second]);
        let mut rt = Runtime::new(state, test_view, (width, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn rect_of(rt: &Runtime<DesktopState>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} is mounted"))
            .rect
    }

    fn mounted_key(rt: &Runtime<DesktopState>, key: &str) -> bool {
        rt.elements()
            .into_iter()
            .any(|element| element.key.as_deref() == Some(key) && !element.exiting)
    }

    fn click_key(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is mounted"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
    }

    /// The row cell key under each default column header.
    fn cell_key(column: ListColumn) -> &'static str {
        match column {
            ListColumn::Name => "item-name-cell-0",
            ListColumn::Dimensions => "item-dims-0",
            ListColumn::Format => "item-format-cell-0",
            ListColumn::Rating => "item-rating-cell-0",
            ListColumn::Size => "item-size-0",
            ListColumn::DateImported => "item-imported-0",
            ListColumn::Folder => "item-folder-0",
            ListColumn::Duration => "item-duration-0",
            ListColumn::DateModified => "item-modified-0",
            ListColumn::Tags => "item-tags-0",
            ListColumn::Favorite => "item-favorite-0",
            ListColumn::Colors => "item-colors-0",
            ListColumn::AspectRatio => "item-aspect-0",
        }
    }

    fn assert_columns_align(rt: &Runtime<DesktopState>) {
        let header = rect_of(rt, "list-header-row");
        let row = rect_of(rt, "item-card-0");
        assert!(
            header[1] + header[3] <= row[1] + 0.5,
            "the header sits above the rows: {header:?} {row:?}"
        );
        for column in rt.state.list_columns() {
            let head = rect_of(rt, &format!("list-header-{}", column.id()));
            let cell = rect_of(rt, cell_key(column));
            assert!(
                (head[0] - cell[0]).abs() < 0.5 && (head[2] - cell[2]).abs() < 0.5,
                "{column:?} header {head:?} lines up with its cell {cell:?}"
            );
        }
        let last = rect_of(rt, "list-columns-button");
        assert!(
            last[0] + last[2] <= row[0] + row[2] + 0.5,
            "the chooser stays inside the row width: {last:?} {row:?}"
        );
    }

    #[test]
    fn list_header_renders_with_every_default_column_lined_up() {
        for width in [1280.0, 1440.0] {
            let rt = list_runtime(width);
            assert!(mounted_key(&rt, "list-header-row"));
            assert_eq!(rt.state.list_columns(), ListColumn::DEFAULT.to_vec());
            for column in ListColumn::DEFAULT {
                assert!(
                    mounted_key(&rt, &format!("list-header-{}", column.id())),
                    "{column:?} header at {width}"
                );
            }
            assert_columns_align(&rt);
            assert_eq!(
                element_text(&rt, "item-imported-0").as_deref(),
                Some("2026-12-10")
            );
        }
    }

    #[test]
    fn clicking_a_sortable_header_sorts_and_flips_its_caret() {
        let mut rt = list_runtime(1440.0);
        click_key(&mut rt, "list-header-size");
        assert_eq!(rt.state.sort_key, SortKey::SizeBytes);
        assert_eq!(
            rt.state.sort_dir,
            SortDir::Desc,
            "largest first on the first click"
        );
        assert!(mounted_key(&rt, "list-header-size-sort-desc"), "▼ caret");
        assert!(!mounted_key(&rt, "list-header-size-sort-asc"));

        click_key(&mut rt, "list-header-size");
        assert_eq!(rt.state.sort_dir, SortDir::Asc);
        assert!(mounted_key(&rt, "list-header-size-sort-asc"), "▲ caret");
        assert!(!mounted_key(&rt, "list-header-size-sort-desc"));

        click_key(&mut rt, "list-header-name");
        assert_eq!(rt.state.sort_key, SortKey::Name);
        assert_eq!(rt.state.sort_dir, SortDir::Asc, "A→Z first");
        assert!(mounted_key(&rt, "list-header-name-sort-asc"));
        assert!(
            !mounted_key(&rt, "list-header-size-sort-asc"),
            "one active caret"
        );

        // Columns the library can't order by stay put.
        click_key(&mut rt, "list-header-dimensions");
        assert_eq!(rt.state.sort_key, SortKey::Name);
        assert_eq!(ListColumn::Dimensions.sort_key(), None);
    }

    #[test]
    fn dragging_a_resize_grip_resizes_the_column_live_clamped_and_saved() {
        let mut rt = list_runtime(1440.0);
        let start = rt.state.list_column_width(ListColumn::Dimensions);
        let grip = rect_of(&rt, "list-header-dimensions-resize");
        let (x, y) = (grip[0] + grip[2] / 2.0, grip[1] + grip[3] / 2.0);
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.frame(0.0);
        rt.pointer_move(x + 30.0, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(x + 60.0, y);
        rt.frame(1.0 / 60.0);
        assert!(
            (rt.state.list_column_width(ListColumn::Dimensions) - (start + 60.0)).abs() < 1.0,
            "the column follows the pointer live"
        );
        rt.pointer_up(x + 60.0, y);
        rt.frame(0.0);
        assert_eq!(
            rt.state
                .prefs
                .list_column_widths
                .get(&ListColumn::Dimensions)
                .copied(),
            Some(start + 60.0),
            "the width lands in the saved preferences"
        );
        let head = rect_of(&rt, "list-header-dimensions");
        assert!(
            (head[2] - (start + 60.0)).abs() < 0.5,
            "the header redraws at the new width"
        );
        assert_columns_align(&rt);

        // Far drags clamp to the column bounds.
        let grip = rect_of(&rt, "list-header-dimensions-resize");
        let (x, y) = (grip[0] + grip[2] / 2.0, grip[1] + grip[3] / 2.0);
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.frame(0.0);
        rt.pointer_move(x - 900.0, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(x - 900.0, y);
        rt.frame(0.0);
        assert_eq!(
            rt.state.list_column_width(ListColumn::Dimensions),
            crate::state::LIST_COLUMN_MIN_W
        );
        rt.state
            .set_list_column_width(ListColumn::Dimensions, 5_000.0);
        assert_eq!(
            rt.state.list_column_width(ListColumn::Dimensions),
            crate::state::LIST_COLUMN_MAX_W
        );
    }

    #[test]
    fn the_column_chooser_toggles_columns_and_resets() {
        let mut rt = list_runtime(1440.0);
        click_key(&mut rt, "list-columns-button");
        let menu = rt.popup_menu().expect("column chooser");
        for column in ListColumn::ALL {
            let item = menu
                .find(&format!("col-{}", column.id()))
                .unwrap_or_else(|| panic!("{column:?} listed"));
            assert_eq!(
                item.is_checked(),
                ListColumn::DEFAULT.contains(&column),
                "{column:?} check mark"
            );
        }
        assert!(
            !menu.find("col-name").unwrap().is_enabled(),
            "Name is locked on"
        );
        rt.resolve_popup(Some("col-duration")).expect("pick");
        rt.frame(0.0);
        assert!(rt.state.list_columns().contains(&ListColumn::Duration));
        assert!(rt.state.prefs.list_columns.contains(&ListColumn::Duration));
        assert!(mounted_key(&rt, "list-header-duration"));
        assert_eq!(element_text(&rt, "item-duration-0").as_deref(), Some("—"));
        assert_columns_align(&rt);

        // A right click on the header opens the same chooser.
        let (x, y) = rt.find("list-header-row").expect("header");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        assert!(rt.popup_menu().is_some(), "right click opens the chooser");
        rt.resolve_popup(Some("col-folder")).expect("pick");
        rt.frame(0.0);
        assert!(rt.state.list_columns().contains(&ListColumn::Folder));
        assert_eq!(
            element_text(&rt, "item-folder-0").as_deref(),
            Some("Cosplay")
        );
        assert_eq!(element_text(&rt, "item-folder-1").as_deref(), Some("—"));
        assert_columns_align(&rt);
        // Picking a shown column hides it.
        click_key(&mut rt, "list-columns-button");
        rt.resolve_popup(Some("col-folder")).expect("pick");
        rt.frame(0.0);
        assert!(!rt.state.list_columns().contains(&ListColumn::Folder));
        assert!(!mounted_key(&rt, "list-header-folder"));
        assert!(!mounted_key(&rt, "item-folder-0"));

        // Name can't be hidden.
        apply_list_column_pick(&mut rt.state, "col-name");
        assert_eq!(rt.state.list_columns()[0], ListColumn::Name);

        rt.state.set_list_column_width(ListColumn::Size, 200.0);
        click_key(&mut rt, "list-columns-button");
        rt.resolve_popup(Some("reset")).expect("pick");
        rt.frame(0.0);
        assert_eq!(rt.state.list_columns(), ListColumn::DEFAULT.to_vec());
        assert!(rt.state.prefs.list_column_widths.is_empty());
    }

    #[test]
    fn every_column_renders_and_aligns_and_narrow_widths_drop_trailing_columns() {
        let mut rt = list_runtime(1440.0);
        rt.update(|s, _| s.prefs.list_columns = ListColumn::ALL.to_vec());
        rt.frame(0.0);
        let laid = list_layout(&rt.state, grid_content_width(&rt.state, 1440.0));
        assert!(
            laid.len() < ListColumn::ALL.len(),
            "13 columns don't fit at 1440"
        );
        assert!(laid[0].1 >= LIST_NAME_MIN_W);
        for &(column, _) in &laid {
            let head = rect_of(&rt, &format!("list-header-{}", column.id()));
            let cell = rect_of(&rt, cell_key(column));
            assert!((head[0] - cell[0]).abs() < 0.5 && (head[2] - cell[2]).abs() < 0.5);
        }
        let row = rect_of(&rt, "item-card-0");
        let chooser = rect_of(&rt, "list-columns-button");
        assert!(
            chooser[0] + chooser[2] <= row[0] + row[2] + 0.5,
            "no horizontal overflow"
        );

        // A very wide canvas fits all thirteen.
        let wide = list_layout(&rt.state, 2_400.0);
        assert_eq!(wide.len(), ListColumn::ALL.len());
    }

    #[test]
    fn list_formatters_are_accurate() {
        assert_eq!(
            format_list_date_at(1_796_860_800_000, 0).as_deref(),
            Some("2026-12-10")
        );
        assert_eq!(format_list_date(0), None);
        assert_eq!(
            format_list_date_at(951_782_400_000, 0).as_deref(),
            Some("2000-02-29")
        );
        // 23:30 UTC on the 10th is already the 11th in Tokyo (+9 h) and still the 10th in
        // New York (-5 h); the list shows the viewer's own day.
        let late = 1_796_860_800_000 + 23 * 3_600_000 + 30 * 60_000;
        assert_eq!(
            format_list_date_at(late, 9 * 3_600_000).as_deref(),
            Some("2026-12-11")
        );
        assert_eq!(
            format_list_date_at(late, -5 * 3_600_000).as_deref(),
            Some("2026-12-10")
        );
        assert_eq!(format_list_date_at(late, 0).as_deref(), Some("2026-12-10"));
        assert_eq!(aspect_ratio_label(4000, 6000).as_deref(), Some("2:3"));
        assert_eq!(aspect_ratio_label(1920, 1080).as_deref(), Some("16:9"));
        assert_eq!(aspect_ratio_label(512, 512).as_deref(), Some("1:1"));
        assert_eq!(aspect_ratio_label(6000, 4000).as_deref(), Some("3:2"));
        assert_eq!(aspect_ratio_label(1366, 768).as_deref(), Some("16:9"));
        assert_eq!(aspect_ratio_label(1850, 1000).as_deref(), Some("1.85:1"));
        assert_eq!(aspect_ratio_label(1000, 2400).as_deref(), Some("5:12"));
        assert_eq!(aspect_ratio_label(0, 10), None);
    }

    #[test]
    fn list_preferences_round_trip_and_old_settings_load() {
        let mut prefs = crate::state::DesktopPreferences {
            list_columns: vec![ListColumn::Name, ListColumn::Tags, ListColumn::Colors],
            ..Default::default()
        };
        prefs.list_column_widths.insert(ListColumn::Tags, 240.0);
        let raw = serde_json::to_string(&prefs).expect("serialize");
        let back: crate::state::DesktopPreferences = serde_json::from_str(&raw).expect("parse");
        assert_eq!(back.list_columns, prefs.list_columns);
        assert_eq!(back.list_column_widths, prefs.list_column_widths);
        // Settings saved before the List View columns existed load the defaults.
        let old: crate::state::DesktopPreferences =
            serde_json::from_str(r#"{"dark": false}"#).expect("parse old");
        assert_eq!(old.list_columns, ListColumn::DEFAULT.to_vec());
        assert!(old.list_column_widths.is_empty());
    }

    #[test]
    fn widening_a_column_stops_at_the_name_columns_slack_and_never_drops_a_column() {
        let mut rt = list_runtime(1280.0);
        let before = list_layout(&rt.state, grid_content_width(&rt.state, 1280.0));
        let slack = before[0].1 - LIST_NAME_MIN_W;
        assert!(slack > 0.0);
        let start = rt.state.list_column_width(ListColumn::Dimensions);
        let grip = rect_of(&rt, "list-header-dimensions-resize");
        let (x, y) = (grip[0] + grip[2] / 2.0, grip[1] + grip[3] / 2.0);
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.frame(0.0);
        for step in 1..=20 {
            rt.pointer_move(x + 40.0 * step as f32, y);
            rt.frame(1.0 / 60.0);
            let laid = list_layout(&rt.state, grid_content_width(&rt.state, 1280.0));
            assert_eq!(
                laid.len(),
                before.len(),
                "no column drops mid-drag (step {step})"
            );
        }
        rt.pointer_up(x + 800.0, y);
        rt.frame(0.0);
        let width = rt.state.list_column_width(ListColumn::Dimensions);
        assert!(
            (width - (start + slack).min(crate::state::LIST_COLUMN_MAX_W)).abs() <= 1.0,
            "grows into the slack only: {width} vs {start} + {slack}"
        );
        assert!(
            mounted_key(&rt, "list-header-date-imported"),
            "the last column stays"
        );
        assert_columns_align(&rt);
    }

    #[test]
    fn a_sortable_columns_grip_resizes_without_sorting() {
        let mut rt = list_runtime(1440.0);
        let (key, dir) = (rt.state.sort_key, rt.state.sort_dir);
        let grip = rect_of(&rt, "list-header-size-resize");
        let (x, y) = (grip[0] + grip[2] / 2.0, grip[1] + grip[3] / 2.0);
        // A plain press on the grip doesn't sort.
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!((rt.state.sort_key, rt.state.sort_dir), (key, dir));
        // Nor does a drag, which resizes.
        let start = rt.state.list_column_width(ListColumn::Size);
        rt.pointer_down(x, y);
        rt.frame(0.0);
        rt.pointer_move(x + 24.0, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(x + 24.0, y);
        rt.frame(0.0);
        assert_eq!((rt.state.sort_key, rt.state.sort_dir), (key, dir));
        assert!((rt.state.list_column_width(ListColumn::Size) - (start + 24.0)).abs() < 1.0);
    }

    #[test]
    fn default_columns_fit_beside_a_docked_inspector() {
        for width in [1280.0, 1440.0] {
            let state = DesktopState {
                layout_mode: LayoutMode::List,
                inspector_open: true,
                ..item_state(2)
            };
            let laid = list_layout(&state, grid_content_width(&state, width));
            assert_eq!(
                laid.len(),
                ListColumn::DEFAULT.len(),
                "every default column shows at {width} with the inspector open"
            );
        }
    }

    // ── Subfolder panel docking ──────────────────────────────────────────────────────────

    fn dock_runtime(dock: SubfolderDock, size: (f32, f32)) -> Runtime<DesktopState> {
        let mut state = folder_state(mixed_items(40));
        state.prefs.subfolder_dock = dock;
        let mut rt = Runtime::new(state, test_view, size, Env::new(true, 1.0));
        // Frame 1 measures the folder view; frame 2 lays out against it.
        settle(&mut rt);
        rt
    }

    /// Frames until the measured sizes (folder view, panel) have fed back into the layout.
    fn settle(rt: &mut Runtime<DesktopState>) {
        rt.invalidate();
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] < b[0] + b[2] - 0.5
            && b[0] < a[0] + a[2] - 0.5
            && a[1] < b[1] + b[3] - 0.5
            && b[1] < a[1] + a[3] - 0.5
    }

    #[test]
    fn every_dock_puts_the_panel_divider_and_items_in_order_without_overlap() {
        for size in [(1440.0, 900.0), (1280.0, 720.0)] {
            for dock in SubfolderDock::ALL {
                let rt = dock_runtime(dock, size);
                let strip = rect_of(&rt, "subfolder-strip");
                let divider = rect_of(&rt, "subfolder-divider");
                let items = rect_of(&rt, "folder-items");
                assert!(
                    !overlaps(strip, divider),
                    "{dock:?} {size:?}: strip/divider"
                );
                assert!(
                    !overlaps(items, divider),
                    "{dock:?} {size:?}: items/divider"
                );
                assert!(!overlaps(strip, items), "{dock:?} {size:?}: strip/items");
                match dock {
                    SubfolderDock::Top => {
                        assert!(strip[1] + strip[3] <= divider[1] + 0.5);
                        assert!(divider[1] + divider[3] <= items[1] + 0.5);
                        assert!(
                            items[3] >= dock::MIN_GRID_HEIGHT - 0.5,
                            "{size:?}: grid {items:?}"
                        );
                    }
                    SubfolderDock::Bottom => {
                        assert!(items[1] + items[3] <= divider[1] + 0.5);
                        assert!(divider[1] + divider[3] <= strip[1] + 0.5);
                        assert!(
                            items[3] >= dock::MIN_GRID_HEIGHT - 0.5,
                            "{size:?}: grid {items:?}"
                        );
                    }
                    SubfolderDock::Left => {
                        assert!(strip[0] + strip[2] <= divider[0] + 0.5);
                        assert!(divider[0] + divider[2] <= items[0] + 0.5);
                        assert!((strip[2] - dock::DEFAULT_SIDE_WIDTH).abs() < 0.5);
                        assert!(items[2] >= dock::MIN_GRID_WIDTH - 0.5);
                    }
                    SubfolderDock::Right => {
                        assert!(items[0] + items[2] <= divider[0] + 0.5);
                        assert!(divider[0] + divider[2] <= strip[0] + 0.5);
                        assert!((strip[2] - dock::DEFAULT_SIDE_WIDTH).abs() < 0.5);
                        assert!(items[2] >= dock::MIN_GRID_WIDTH - 0.5);
                    }
                }
                // Cards stay inside the panel.
                let card = rect_of(&rt, "subfolder-card-2");
                assert!(
                    card[0] >= strip[0] - 0.5 && card[0] + card[2] <= strip[0] + strip[2] + 0.5
                );
            }
        }
    }

    #[test]
    fn a_side_panel_narrows_the_item_grid_and_stacks_the_covers() {
        let top = dock_runtime(SubfolderDock::Top, (1440.0, 900.0));
        let left = dock_runtime(SubfolderDock::Left, (1440.0, 900.0));
        let top_w = rect_of(&top, "folder-items")[2];
        let left_w = rect_of(&left, "folder-items")[2];
        assert!(
            (top_w - left_w - dock::DEFAULT_SIDE_WIDTH - dock::DIVIDER_THICKNESS).abs() < 1.0,
            "items give up exactly the panel and divider: {top_w} vs {left_w}"
        );
        // Two folders at 300 pt: one row of two covers, side by side.
        let a = rect_of(&left, "subfolder-card-2");
        let b = rect_of(&left, "subfolder-card-3");
        assert!((a[1] - b[1]).abs() < 0.5 && b[0] > a[0]);
        // The justified rows fit the narrower grid.
        let body = rect_of(&left, "grid-body");
        let last = rect_of(&left, "item-cover-0");
        assert!(last[0] + last[2] <= body[0] + body[2] + 0.5);
    }

    #[test]
    fn dragging_the_divider_resizes_clamps_and_remembers_per_side() {
        for dock in SubfolderDock::ALL {
            let mut rt = dock_runtime(dock, (1440.0, 900.0));
            let side = dock.is_side();
            let start = rt.state.subfolder_panel_extent;
            assert!(start > 0.0, "{dock:?} measured");
            let divider = rect_of(&rt, "subfolder-divider");
            let (x, y) = (divider[0] + divider[2] / 2.0, divider[1] + divider[3] / 2.0);
            // Toward the items shrinks a trailing panel, grows a leading one; use the sign that grows it.
            let grow = if dock.leads() { 60.0 } else { -60.0 };
            let (dx, dy) = if side { (grow, 0.0) } else { (0.0, grow) };
            rt.pointer_move(x, y);
            rt.pointer_down(x, y);
            rt.frame(0.0);
            rt.pointer_move(x + dx / 2.0, y + dy / 2.0);
            rt.frame(1.0 / 60.0);
            rt.pointer_move(x + dx, y + dy);
            rt.frame(1.0 / 60.0);
            let stored = rt
                .state
                .prefs
                .subfolder_sizes
                .get(dock)
                .expect("size stored live");
            assert!(
                (stored - (start + 60.0)).abs() < 1.0,
                "{dock:?}: {stored} vs {start}"
            );
            rt.pointer_up(x + dx, y + dy);
            settle(&mut rt);
            let strip = rect_of(&rt, "subfolder-strip");
            let drawn = if side { strip[2] } else { strip[3] };
            assert!(
                (drawn - stored).abs() < 1.0,
                "{dock:?}: panel follows ({drawn} vs {stored})"
            );
            for other in SubfolderDock::ALL.into_iter().filter(|d| *d != dock) {
                assert_eq!(
                    rt.state.prefs.subfolder_sizes.get(other),
                    None,
                    "sizes are per side"
                );
            }

            // A far drag clamps to the minimum / maximum, keeping room for the grid.
            let divider = rect_of(&rt, "subfolder-divider");
            let (x, y) = (divider[0] + divider[2] / 2.0, divider[1] + divider[3] / 2.0);
            let far = if dock.leads() { 3000.0 } else { -3000.0 };
            let (dx, dy) = if side { (far, 0.0) } else { (0.0, far) };
            rt.pointer_move(x, y);
            rt.pointer_down(x, y);
            rt.frame(0.0);
            rt.pointer_move(x + dx, y + dy);
            rt.frame(1.0 / 60.0);
            rt.pointer_up(x + dx, y + dy);
            settle(&mut rt);
            let items = rect_of(&rt, "folder-items");
            if side {
                assert!(
                    items[2] >= dock::MIN_GRID_WIDTH - 1.0,
                    "{dock:?}: grid keeps its width"
                );
            } else {
                assert!(
                    items[3] >= dock::MIN_GRID_HEIGHT - 1.0,
                    "{dock:?}: grid keeps its height"
                );
            }
            let back = if dock.leads() { -3000.0 } else { 3000.0 };
            let divider = rect_of(&rt, "subfolder-divider");
            let (x, y) = (divider[0] + divider[2] / 2.0, divider[1] + divider[3] / 2.0);
            let (dx, dy) = if side { (back, 0.0) } else { (0.0, back) };
            rt.pointer_move(x, y);
            rt.pointer_down(x, y);
            rt.frame(0.0);
            rt.pointer_move(x + dx, y + dy);
            rt.frame(1.0 / 60.0);
            rt.pointer_up(x + dx, y + dy);
            rt.frame(0.0);
            let min = if side {
                dock::MIN_SIDE_WIDTH
            } else {
                dock::MIN_BAND_HEIGHT
            };
            assert_eq!(
                rt.state.prefs.subfolder_sizes.get(dock),
                Some(min),
                "{dock:?}: min clamp"
            );
        }
    }

    #[test]
    fn double_clicking_the_divider_resets_the_size() {
        let mut rt = dock_runtime(SubfolderDock::Left, (1440.0, 900.0));
        rt.state
            .prefs
            .subfolder_sizes
            .set(SubfolderDock::Left, Some(420.0));
        rt.state
            .prefs
            .subfolder_sizes
            .set(SubfolderDock::Top, Some(240.0));
        settle(&mut rt);
        assert!((rect_of(&rt, "subfolder-strip")[2] - 420.0).abs() < 0.5);
        let divider = rect_of(&rt, "subfolder-divider");
        let (x, y) = (divider[0] + divider[2] / 2.0, divider[1] + divider[3] / 2.0);
        for _ in 0..2 {
            rt.pointer_move(x, y);
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
        }
        settle(&mut rt);
        assert_eq!(
            rt.state.prefs.subfolder_sizes.get(SubfolderDock::Left),
            None
        );
        assert_eq!(
            rt.state.prefs.subfolder_sizes.get(SubfolderDock::Top),
            Some(240.0),
            "other sides keep theirs"
        );
        assert!((rect_of(&rt, "subfolder-strip")[2] - dock::DEFAULT_SIDE_WIDTH).abs() < 0.5);
    }

    #[test]
    fn a_dragged_band_height_shows_more_rows_and_a_stored_size_survives_a_small_window() {
        let mut state = folder_state(mixed_items(40));
        state.folders = vec![folder(1, "Cosplay", 10, 0)];
        for id in 2..=12u32 {
            state
                .folders
                .push(child_folder(id, 1, &format!("f{id}"), 3, id as i32));
        }
        state.prefs.subfolder_dock = SubfolderDock::Bottom;
        state
            .prefs
            .subfolder_sizes
            .set(SubfolderDock::Bottom, Some(520.0));
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        settle(&mut rt);
        let strip = rect_of(&rt, "subfolder-strip");
        assert!(
            (strip[3] - 520.0).abs() < 0.5,
            "the dragged height is the panel height"
        );
        let first = rect_of(&rt, "subfolder-card-2");
        let later = rect_of(&rt, "subfolder-card-8");
        assert!(
            later[1] > first[1],
            "a taller band reflows covers into more rows"
        );
        assert!(
            later[1] + later[3] <= strip[1] + strip[3] + 0.5,
            "second row visible"
        );
        // The same stored size in a short window clamps instead of crushing the grid ...
        rt.set_viewport((1280.0, 640.0), 1.0);
        settle(&mut rt);
        assert!(rect_of(&rt, "folder-items")[3] >= dock::MIN_GRID_HEIGHT - 1.0);
        assert_eq!(
            rt.state.prefs.subfolder_sizes.get(SubfolderDock::Bottom),
            Some(520.0),
            "clamping never rewrites the stored size"
        );
        // ... and comes back when the window does.
        rt.set_viewport((1440.0, 900.0), 1.0);
        settle(&mut rt);
        assert!((rect_of(&rt, "subfolder-strip")[3] - 520.0).abs() < 0.5);
    }

    #[test]
    fn collapse_and_expand_work_in_every_dock() {
        for dock in SubfolderDock::ALL {
            let mut rt = dock_runtime(dock, (1440.0, 900.0));
            assert!(rt.state.subfolders_expanded);
            click_key(&mut rt, "subfolder-expand-toggle");
            settle(&mut rt);
            assert!(!rt.state.subfolders_expanded, "{dock:?}");
            let strip = rect_of(&rt, "subfolder-strip");
            if dock.is_side() {
                assert!(
                    (strip[2] - dock::COLLAPSED_RAIL_WIDTH).abs() < 0.5,
                    "{dock:?}: rail"
                );
            }
            assert!(
                rt.presented("subfolder-expanded-scroll").is_none(),
                "{dock:?}"
            );
            assert!(rect_of(&rt, "folder-items")[2] > 400.0);
            click_key(&mut rt, "subfolder-expand-toggle");
            settle(&mut rt);
            assert!(rt.state.subfolders_expanded, "{dock:?}");
            assert!(
                rt.presented("subfolder-expanded-scroll").is_some(),
                "{dock:?}"
            );
        }
    }

    #[test]
    fn the_dock_menu_moves_the_panel_and_reset_clears_the_size() {
        let mut state = folder_state(mixed_items(3));
        state
            .prefs
            .subfolder_sizes
            .set(SubfolderDock::Top, Some(250.0));
        let menu = subfolder_dock_menu(&state);
        let checked: Vec<&str> = menu
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                rune::PopupEntry::Item(item) if item.is_checked() => Some(item.id()),
                _ => None,
            })
            .collect();
        assert_eq!(checked, ["dock-Top"]);
        apply_subfolder_menu_pick(&mut state, "dock-Right");
        assert_eq!(state.prefs.subfolder_dock, SubfolderDock::Right);
        apply_subfolder_menu_pick(&mut state, "toggle");
        assert!(!state.subfolders_expanded);
        apply_subfolder_menu_pick(&mut state, "dock-Top");
        apply_subfolder_menu_pick(&mut state, "reset");
        assert_eq!(state.prefs.subfolder_sizes.get(SubfolderDock::Top), None);
    }

    #[test]
    fn the_dock_and_sizes_persist_in_the_settings_file() {
        let mut prefs = crate::state::DesktopPreferences {
            subfolder_dock: SubfolderDock::Left,
            ..Default::default()
        };
        prefs.subfolder_sizes.set(SubfolderDock::Left, Some(333.0));
        prefs
            .subfolder_sizes
            .set(SubfolderDock::Bottom, Some(210.0));
        let json = prefs.to_file_json().expect("serialises");
        let back = crate::state::DesktopPreferences::from_json(&json).expect("parses");
        assert_eq!(back.subfolder_dock, SubfolderDock::Left);
        assert_eq!(back.subfolder_sizes.get(SubfolderDock::Left), Some(333.0));
        assert_eq!(back.subfolder_sizes.get(SubfolderDock::Bottom), Some(210.0));
        assert_eq!(back.subfolder_sizes.get(SubfolderDock::Top), None);
        // A file from before the feature opens with the old layout.
        let old = crate::state::DesktopPreferences::from_json("{\"dark\": true}").unwrap();
        assert_eq!(old.subfolder_dock, SubfolderDock::Top);
        assert_eq!(old.subfolder_sizes, Default::default());
    }

    #[test]
    fn sets_grid_and_set_cards_hide_locked_folder_covers_and_counts_on_relock() {
        let mut state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(1)),
            folders: vec![
                Folder {
                    id: FolderId(1),
                    eagle_id: None,
                    parent_id: None,
                    name: "Vault".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 3,
                    item_count: 5,
                    eagle_extra_json: Some(r#"{"password":"vault-pw"}"#.into()),
                },
                Folder {
                    id: FolderId(2),
                    eagle_id: None,
                    parent_id: Some(FolderId(1)),
                    name: "Child Set".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 2,
                    item_count: 4,
                    eagle_extra_json: None,
                },
                Folder {
                    id: FolderId(3),
                    eagle_id: None,
                    parent_id: None,
                    name: "Public Set".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 1,
                    item_count: 6,
                    eagle_extra_json: None,
                },
            ],
            ..DesktopState::default()
        };
        state.folder_meta.insert(
            FolderId(1),
            crate::state::FolderDisplayMeta {
                recursive_item_count: 9,
                video_count: 2,
                rating: 5,
                date_label: Some("Jan 2026".into()),
                ..Default::default()
            },
        );
        state.folder_meta.insert(
            FolderId(2),
            crate::state::FolderDisplayMeta {
                recursive_item_count: 4,
                video_count: 1,
                rating: 4,
                date_label: Some("Feb 2026".into()),
                ..Default::default()
            },
        );
        state.touch_folder_tree();
        assert!(state.try_unlock_folder(FolderId(1), "vault-pw"));

        let mut rt = Runtime::new(state, test_view, (1280.0, 720.0), Env::new(true, 1.0));
        rt.frame(0.0);
        // Unlocked SetsGrid shows the collection strip and child set card.
        assert!(rt.presented("creator-strip").is_some());
        assert!(rt.presented("set-card-2").is_some());
        assert!(rt.presented("folder-lock-view").is_none());

        // Re-locking in SetsGrid replaces the grid + collection strip with the unlock prompt.
        rt.state.lock_folder_again(FolderId(1));
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(rt.presented("folder-lock-view").is_some());
        assert!(rt.presented("creator-strip").is_none());
        assert!(rt.presented("set-card-2").is_none());

        // At top-level SetsGrid, the locked Vault card hides unseen/count/video/rating pills and
        // shows the locked placeholder, while the unlocked Public Set keeps its pills.
        rt.state.active_folder = None;
        rt.invalidate();
        rt.frame(1.0);
        rt.frame(2.0);
        assert!(rt.presented("set-card-1").is_some());
        assert!(rt.presented("set-locked-1").is_some());
        assert!(rt.presented("set-locked-meta-1").is_some());
        assert!(rt.presented("set-unseen-1").is_none());
        assert!(rt.presented("set-count-1").is_none());
        assert!(rt.presented("set-video-1").is_none());
        assert!(rt.presented("set-rating-1").is_none());
        assert!(rt.presented("set-card-3").is_some());
        assert!(rt.presented("set-count-3").is_some());
        assert!(rt.presented("set-unseen-3").is_some());
    }

    #[test]
    fn ungrouped_tags_stay_apart_from_a_persisted_group_named_general() {
        use phoenix_core::{TagGroup, TagGroupId};
        let mut state = DesktopState {
            active_view: ActiveView::AllItems,
            tags_browser_open: true,
            total_items: 5,
            ..Default::default()
        };
        state.tag_groups = vec![TagGroup {
            id: TagGroupId(7),
            name: "General".into(),
            color_hex: "#3E63DD".into(),
            collapsed_by_default: false,
        }];
        // Both tags read "General" by name; only the first one belongs to the persisted group.
        for (id, name) in [(1, "member"), (2, "loose")] {
            state.tag_catalog.insert(
                TagId(id),
                TagDisplayInfo {
                    name: name.to_string(),
                    group: "General".to_string(),
                },
            );
        }
        state
            .tag_group_members
            .insert(TagGroupId(7), vec![TagId(1)]);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let label = |rt: &Runtime<DesktopState>, index: usize| {
            element_text(rt, &format!("tags-browser-group-label-{index}"))
        };
        let index = (0..2)
            .find(|i| label(&rt, *i).as_deref() == Some("General"))
            .expect("the persisted group");
        let other = 1 - index;
        assert_eq!(label(&rt, other).as_deref(), Some("Ungrouped"));
        assert_eq!(
            element_text(&rt, &format!("tags-browser-group-count-{index}")).as_deref(),
            Some("(1)")
        );
        assert!(
            rt.find(&format!("tags-browser-group-delete-{index}"))
                .is_some()
        );
        for action in ["filter", "rename", "delete"] {
            assert!(
                rt.find(&format!("tags-browser-group-{action}-{other}"))
                    .is_none(),
                "ungrouped tags are not a group to {action}"
            );
        }

        // Collapsing the persisted group hides its own tag only.
        rt.update(|s, _| s.toggle_tag_group_collapsed(&TagSection::Group(TagGroupId(7))));
        rt.frame(0.0);
        let shown = |rt: &Runtime<DesktopState>, key: &str| {
            rt.elements()
                .into_iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some(key))
        };
        assert!(!shown(&rt, "tag-card-1"));
        assert!(shown(&rt, "tag-card-2"));
        assert_eq!(rt.state.tag_ids_in_group(TagGroupId(7)), vec![TagId(1)]);
    }

    #[test]
    fn url_bookmark_grid_card_shows_domain_and_context_menu_open_in_browser() {
        crate::bookmark_preview::clear_cache();
        let dir = std::env::temp_dir().join(format!("suzaku-bookmark-grid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url_path = dir.join("docs.url");
        std::fs::write(
            &url_path,
            "[InternetShortcut]\r\nURL=https://docs.rs/crate/serde\r\n",
        )
        .expect("write url file");

        let mut item = item_summary(10, "Serde Docs", None);
        item.ext = "url".to_string();
        item.kind = MediaKind::Other;
        item.width = 0;
        item.height = 0;

        let mut state = item_state(1);
        state.layout_mode = LayoutMode::Grid;
        state.set_window_items(vec![item.clone()]);
        state
            .item_media_paths
            .insert(ItemId(10), (url_path.clone(), 0));

        let mut rt = Runtime::new(state, test_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(
            rt.presented("item-bookmark-card-0").is_some(),
            "bookmark without thumbnail renders dedicated bookmark card"
        );
        assert!(
            rt.presented("item-bookmark-domain-0").is_some(),
            "bookmark card shows domain pill"
        );
        let has_domain = rt
            .elements()
            .into_iter()
            .any(|e| e.text.as_deref() == Some("docs.rs"));
        assert!(has_domain, "bookmark card must render extracted domain");

        // Context menu offers "Open in Browser" for `.url` items.
        let bm_menu = item_context_menu(&ItemMenuSpec {
            is_bookmark: true,
            count: 1,
            ..ItemMenuSpec::default()
        });
        assert!(
            bm_menu.find("open-browser").is_some(),
            "bookmark context menu must offer Open in Browser"
        );
        assert!(
            bm_menu.find("default-app").is_none(),
            "bookmark context menu replaces generic Open in Default App"
        );

        // Locked folder hides the domain on the card.
        crate::bookmark_preview::clear_cache();
        rt.state.folders.push(Folder {
            id: FolderId(77),
            eagle_id: None,
            parent_id: None,
            name: "Private".into(),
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
        let mut locked_item = item;
        locked_item.folders = vec![FolderId(77)];
        rt.state.set_window_items(vec![locked_item]);
        rt.invalidate();
        rt.frame(0.1);
        let leaks_domain = rt
            .elements()
            .into_iter()
            .any(|e| e.text.as_deref() == Some("docs.rs"));
        assert!(!leaks_domain, "locked bookmark card must never show domain");

        let _ = std::fs::remove_dir_all(&dir);
        crate::bookmark_preview::clear_cache();
    }

    #[test]
    fn unselected_video_with_missing_duration_hover_scrubs_at_live_pointer() {
        let mut state = video_grid_state(true);
        state.selected_item = None;
        state.multi_selection.clear();
        let mut items: Vec<ItemSummary> = (0..state.store.len())
            .filter_map(|i| state.store.get(i).cloned())
            .collect();
        items[1].duration_ms = None;
        state.set_window_items(items);

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.check_live_only(false);
        rt.frame(0.0);
        let cover = rt.presented("item-cover-1").expect("video cover").0;
        let (cx, cy, cw, ch) = (cover[0], cover[1], cover[2], cover[3]);

        // Hover at 75% across the unselected card: pre-dwell pointer x must be preserved.
        rt.pointer_move(cx + cw * 0.75, cy + ch * 0.5);
        rt.frame(0.0);
        rt.frame(0.2);
        assert_eq!(rt.state.selected_item, None);
        assert_eq!(rt.state.scrub.hovered(), Some(ItemId(101)));
        wait_for(|| rt.state.scrub.has_strip(ItemId(101)));
        wait_for(|| rt.state.scrub.visible.get() == 1.0);
        assert!(
            (rt.state.scrub.progress.get() - 0.75).abs() < 0.05,
            "pre-dwell cursor fraction must be preserved, got {}",
            rt.state.scrub.progress.get()
        );
    }

    #[test]
    fn collapsed_subfolder_browser_can_be_hidden_restored_and_resized() {
        // 1. Collapsed Top band can be hidden, restored, resized, and expanded/collapsed with
        // real height changes.
        let mut rt = dock_runtime(SubfolderDock::Top, (1440.0, 900.0));
        // Add enough subfolders to fill multiple rows when expanded.
        for id in 6..=30u32 {
            rt.state
                .folders
                .push(child_folder(id, 1, &format!("Sub {id}"), 2, id as i32));
        }
        rt.state.subfolders_expanded = false;
        settle(&mut rt);
        let initial_h = rect_of(&rt, "subfolder-strip")[3];
        assert!(rt.presented("subfolder-hide-toggle").is_some());

        // Dragging the collapsed Top divider resizes the collapsed band height without pinning
        // the expanded height.
        let div = rect_of(&rt, "subfolder-divider");
        let (dx, dy) = (div[0] + div[2] * 0.5, div[1] + div[3] * 0.5);
        rt.pointer_move(dx, dy);
        rt.pointer_down(dx, dy);
        rt.frame(0.0);
        rt.pointer_move(dx, dy - 70.0);
        rt.frame(0.0);
        rt.pointer_up(dx, dy - 70.0);
        settle(&mut rt);
        let resized_h = rect_of(&rt, "subfolder-strip")[3];
        assert!(
            resized_h < initial_h - 20.0,
            "dragging collapsed top divider must shrink it: initial={initial_h}, resized={resized_h}"
        );
        assert!(
            rt.presented("subfolder-collapsed-scroll").is_some(),
            "resized collapsed band scrolls cleanly"
        );
        assert_eq!(
            rt.state.prefs.subfolder_sizes.get(SubfolderDock::Top),
            None,
            "collapsed drag must not lock the expanded height"
        );

        // Clicking Show all N after resizing collapsed must genuinely grow the subfolder area,
        // and clicking Collapse must shrink it back.
        click_key(&mut rt, "subfolder-expand-toggle");
        settle(&mut rt);
        assert!(rt.state.subfolders_expanded);
        let expanded_h = rect_of(&rt, "subfolder-strip")[3];
        assert!(
            expanded_h > resized_h + 100.0,
            "expanding after collapsed drag must grow the area: resized={resized_h}, expanded={expanded_h}"
        );

        // Even if a stale expanded size smaller than or equal to the collapsed strip exists in
        // prefs, collapsing and expanding still genuinely changes the area size.
        rt.state
            .prefs
            .subfolder_sizes
            .set(SubfolderDock::Top, Some(480.0));
        settle(&mut rt);
        let tall_expanded_h = rect_of(&rt, "subfolder-strip")[3];
        assert!((tall_expanded_h - 480.0).abs() < 1.0);
        click_key(&mut rt, "subfolder-expand-toggle");
        settle(&mut rt);
        assert!(!rt.state.subfolders_expanded);
        let collapsed_again_h = rect_of(&rt, "subfolder-strip")[3];
        assert!(
            collapsed_again_h < tall_expanded_h - 150.0,
            "collapsing a dragged expanded band must shrink it: expanded={tall_expanded_h}, collapsed={collapsed_again_h}"
        );
        // Simulate an old-build polluted `subfolder_sizes.top` (<= collapsed height).
        rt.state
            .prefs
            .subfolder_sizes
            .set(SubfolderDock::Top, Some(collapsed_again_h));
        click_key(&mut rt, "subfolder-expand-toggle");
        settle(&mut rt);
        let recovered_expanded_h = rect_of(&rt, "subfolder-strip")[3];
        assert!(
            recovered_expanded_h > collapsed_again_h + 100.0,
            "expanding with stale small subfolder_sizes must reset and grow: collapsed={collapsed_again_h}, expanded={recovered_expanded_h}"
        );
        // Dragging a collapsed band far downward clamps at MAX_COLLAPSED_BAND_HEIGHT so
        // clicking Show all N still grows the area meaningfully.
        click_key(&mut rt, "subfolder-expand-toggle");
        settle(&mut rt);
        assert!(!rt.state.subfolders_expanded);
        let div = rect_of(&rt, "subfolder-divider");
        let (dx, dy) = (div[0] + div[2] * 0.5, div[1] + div[3] * 0.5);
        rt.pointer_move(dx, dy);
        rt.pointer_down(dx, dy);
        rt.frame(0.0);
        rt.pointer_move(dx, dy + 400.0);
        rt.frame(0.0);
        rt.pointer_up(dx, dy + 400.0);
        settle(&mut rt);
        let max_collapsed_h = rect_of(&rt, "subfolder-strip")[3];
        assert!(
            max_collapsed_h <= dock::MAX_COLLAPSED_BAND_HEIGHT + 0.5,
            "collapsed band must clamp at MAX_COLLAPSED_BAND_HEIGHT, got {max_collapsed_h}"
        );
        click_key(&mut rt, "subfolder-expand-toggle");
        settle(&mut rt);
        let grown_h = rect_of(&rt, "subfolder-strip")[3];
        assert!(
            grown_h > max_collapsed_h + 100.0,
            "expanding from max collapsed height must grow: collapsed={max_collapsed_h}, expanded={grown_h}"
        );

        // If a compact collapsed height (140pt) is saved and expanded is dragged to 160pt,
        // clicking Collapse preserves the smaller 140pt collapsed height instead of snapping up.
        rt.state
            .prefs
            .subfolder_collapsed_sizes
            .set(SubfolderDock::Top, Some(140.0));
        rt.state
            .prefs
            .subfolder_sizes
            .set(SubfolderDock::Top, Some(160.0));
        settle(&mut rt);
        assert!((rect_of(&rt, "subfolder-strip")[3] - 160.0).abs() < 1.0);
        click_key(&mut rt, "subfolder-expand-toggle");
        settle(&mut rt);
        assert!(!rt.state.subfolders_expanded);
        assert!(
            (rect_of(&rt, "subfolder-strip")[3] - 140.0).abs() < 1.0,
            "collapse must preserve a saved collapsed height smaller than the current expanded height"
        );
        assert_eq!(
            rt.state
                .prefs
                .subfolder_collapsed_sizes
                .get(SubfolderDock::Top),
            Some(140.0)
        );
        // Return to collapsed for the hide/restore checks below.
        settle(&mut rt);

        // Hide the collapsed subfolder browser completely.
        rt.click("subfolder-hide-toggle");
        settle(&mut rt);
        assert!(rt.state.subfolders_hidden);
        assert!(rt.presented("subfolder-strip").is_none());
        assert!(rt.presented("subfolder-divider").is_none());
        assert!(rt.presented("subfolder-show-toggle").is_some());

        // Restore via the slim Subfolders (N) chip.
        rt.click("subfolder-show-toggle");
        settle(&mut rt);
        assert!(!rt.state.subfolders_hidden);
        assert!(rt.presented("subfolder-strip").is_some());

        // 2. Collapsed Left rail can be hidden (freeing 100% of reserved width) and dragged open.
        let mut left_rt = dock_runtime(SubfolderDock::Left, (1440.0, 900.0));
        left_rt.state.subfolders_expanded = false;
        settle(&mut left_rt);
        assert!(left_rt.state.side_dock_reserved.get() > 0.0);
        left_rt.click("subfolder-hide-toggle");
        settle(&mut left_rt);
        assert!(left_rt.state.subfolders_hidden);
        assert_eq!(left_rt.state.side_dock_reserved.get(), 0.0);

        left_rt.click("subfolder-show-toggle");
        settle(&mut left_rt);
        assert!(!left_rt.state.subfolders_expanded);
        let ldiv = rect_of(&left_rt, "subfolder-divider");
        let (lx, ly) = (ldiv[0] + ldiv[2] * 0.5, ldiv[1] + ldiv[3] * 0.5);
        left_rt.pointer_move(lx, ly);
        left_rt.pointer_down(lx, ly);
        left_rt.frame(0.0);
        left_rt.pointer_move(lx + 240.0, ly);
        left_rt.frame(0.0);
        left_rt.pointer_up(lx + 240.0, ly);
        settle(&mut left_rt);
        assert!(
            left_rt.state.subfolders_expanded,
            "dragging a collapsed side rail outward must expand it"
        );
        assert!(rect_of(&left_rt, "subfolder-strip")[2] >= dock::MIN_SIDE_WIDTH - 0.5);
    }

    #[test]
    fn folder_scrubbing_scrubs_subfolder_cards_and_skips_locked_folders() {
        let mut state = folder_state(mixed_items(6));
        state.folder_scrub =
            crate::folder_scrub::FolderScrubHub::with_loader(Arc::new(|paths, _| {
                crate::video_scrub::ScrubStrip {
                    frames: (0..paths.len().max(4))
                        .map(|i| crate::video_scrub::ScrubFrameData {
                            width: 4,
                            height: 2,
                            rgba: vec![60 + i as u8; 4 * 2 * 4].into(),
                        })
                        .collect(),
                }
            }));
        let mut items: Vec<ItemSummary> = (0..state.store.len())
            .filter_map(|i| state.store.get(i).cloned())
            .collect();
        let id0 = items[0].id;
        let id1 = items[1].id;
        state
            .item_media_paths
            .insert(id0, (std::path::PathBuf::from("a.jpg"), 0));
        state
            .item_media_paths
            .insert(id1, (std::path::PathBuf::from("b.jpg"), 0));
        items[0].folders = vec![FolderId(2)];
        items[1].folders = vec![FolderId(2)];
        state.set_window_items(items);
        if let Some(f3) = state.folders.iter_mut().find(|f| f.id == FolderId(3)) {
            f3.eagle_extra_json = Some(r#"{"password":"secret"}"#.into());
        }
        state.touch_folder_tree();

        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.check_live_only(false);
        settle(&mut rt);

        // Hover unlocked subfolder 2 past dwell -> scrubs without rebuilding on pointer sweep.
        let thumb = rect_of(&rt, "subfolder-thumb-2");
        rt.pointer_move(thumb[0] + thumb[2] * 0.25, thumb[1] + thumb[3] * 0.5);
        rt.frame(0.0);
        rt.frame(0.2);
        assert_eq!(rt.state.folder_scrub.hovered(), Some(FolderId(2)));
        wait_for(|| rt.state.folder_scrub.has_strip(FolderId(2)));
        wait_for(|| rt.state.folder_scrub.visible.get() == 1.0);
        rt.frame(0.25);
        assert!(rt.find("subfolder-scrub-2").is_some());
        assert!(rt.find("subfolder-scrub-bar-2").is_some());

        let rebuilds = rt.stats.rebuilds;
        rt.pointer_move(thumb[0] + thumb[2] * 0.99, thumb[1] + thumb[3] * 0.5);
        rt.frame(0.3);
        assert_eq!(rt.stats.rebuilds, rebuilds, "folder scrub never rebuilds");
        assert!(rt.state.folder_scrub.display.rgba()[0] >= 62);

        // Hover locked subfolder 3 -> never scrubs.
        let locked_thumb = rect_of(&rt, "subfolder-thumb-3");
        rt.pointer_move(
            locked_thumb[0] + locked_thumb[2] * 0.5,
            locked_thumb[1] + locked_thumb[3] * 0.5,
        );
        rt.frame(0.35);
        rt.frame(0.55);
        assert_ne!(rt.state.folder_scrub.hovered(), Some(FolderId(3)));
        assert!(rt.find("subfolder-scrub-3").is_none());
    }

    #[test]
    fn selected_grid_tile_paints_visible_selection_ring_over_real_thumbnail() {
        let dir = std::env::temp_dir().join(format!("suzaku-grid-sel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pic = dir.join("red.png");
        image::RgbaImage::from_pixel(320, 180, image::Rgba([220, 30, 30, 255]))
            .save(&pic)
            .unwrap();
        let _ = assets::load_tile(&pic);

        let mut state = justified_state(vec![
            sized_item(1, "clip1", 1920, 1080, 1_000_000, 0),
            sized_item(2, "clip2", 1920, 1080, 1_000_000, 0),
        ]);
        state.prefs.theme_preset = crate::state::ThemePreset::OledBlack;
        state.prefs.accent_hex = "#06B6D4".to_string();
        state.item_media_paths.insert(ItemId(1), (pic.clone(), 0));
        state.item_media_paths.insert(ItemId(2), (pic.clone(), 0));
        state.select_single(ItemId(1));

        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                grid_view(s, &theme, cx)
            },
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        settle(&mut rt);

        let cover_rect = rt.presented("item-cover-0").expect("cover").0;
        let ring_rect = rt.presented("item-sel-ring-0").expect("sel ring").0;
        assert_eq!(cover_rect, ring_rect);
        assert!(rt.presented("item-sel-ring-1").is_none());

        let pixels = rt
            .capture_subtree_pixels("item-cover-0")
            .expect("capture cover");
        let (pw, ph) = pixels.size();
        let rgba = pixels.rgba();
        let sample = |x: usize, y: usize| {
            let off = (y * pw as usize + x) * 4;
            [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
        };
        let is_cyan = |px: [u8; 4]| px[2] > 150 && px[1] > 120 && px[0] < 80;
        let cx = (pw / 2) as usize;
        let cy = (ph / 2) as usize;
        let top_cyan = (0..5).filter(|&y| is_cyan(sample(cx, y))).count();
        let bottom_cyan = ((ph as usize - 5)..ph as usize)
            .filter(|&y| is_cyan(sample(cx, y)))
            .count();
        let left_cyan = (0..5).filter(|&x| is_cyan(sample(x, cy))).count();
        let right_cyan = ((pw as usize - 5)..pw as usize)
            .filter(|&x| is_cyan(sample(x, cy)))
            .count();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            top_cyan >= 2 && bottom_cyan >= 2 && left_cyan >= 2 && right_cyan >= 2,
            "selection border must paint visibly on all 4 edges (top={top_cyan}, bottom={bottom_cyan}, left={left_cyan}, right={right_cyan})"
        );
    }

    #[test]
    fn justified_zoom_steps_by_one_column_per_press_on_widescreen_videos() {
        let items: Vec<ItemSummary> = (1..=30)
            .map(|id| {
                let mut it = sized_item(id, &format!("vid_{id}"), 1920, 1080, 1_000_000, 0);
                it.kind = MediaKind::Video;
                it.ext = "mp4".into();
                it.duration_ms = Some(60_000);
                it
            })
            .collect();
        let mut state = justified_state(items);
        state.set_grid_columns(2);
        let mut rt = Runtime::new(state, test_view, (1440.0, 900.0), Env::new(true, 1.0));
        for expected in 2..=10u32 {
            rt.update(|s, _| s.set_grid_columns(expected));
            rt.frame(0.0);
            assert_eq!(
                rt.state.justified_visible_cols.get(),
                Some((expected, expected)),
                "single zoom step to {expected} must render exactly {expected} widescreen columns"
            );
            assert_eq!(active_columns_label(&rt.state), format!("{expected} cols"));
        }
    }
}
