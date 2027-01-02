//! Where the subfolder panel docks relative to a folder's items, and how big it is.
//!
//! Pure layout maths, no UI: which side, the default / minimum / maximum extent of the panel
//! along its split axis, the effect of a drag, and the per-side sizes the preferences store.
//! `grid.rs` turns the numbers into elements and the drag handler.

use serde::{Deserialize, Serialize};

/// Which edge of the folder view the subfolder panel sits on (persisted; default: top).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubfolderDock {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

impl SubfolderDock {
    pub const ALL: [SubfolderDock; 4] = [Self::Top, Self::Bottom, Self::Left, Self::Right];

    pub fn label(self) -> &'static str {
        match self {
            Self::Top => "Top",
            Self::Bottom => "Bottom",
            Self::Left => "Left",
            Self::Right => "Right",
        }
    }

    /// A left or right panel: it splits the width and scrolls vertically.
    pub fn is_side(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    /// The panel comes first (top / left) in reading order, so dragging towards the grid grows it.
    pub fn leads(self) -> bool {
        matches!(self, Self::Top | Self::Left)
    }
}

/// The dragged extent of the panel on each side: its height when docked top or bottom, its width
/// when docked left or right. `None` means "never dragged": the panel uses its default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubfolderSizes {
    pub top: Option<f32>,
    pub bottom: Option<f32>,
    pub left: Option<f32>,
    pub right: Option<f32>,
}

impl SubfolderSizes {
    pub fn get(&self, dock: SubfolderDock) -> Option<f32> {
        match dock {
            SubfolderDock::Top => self.top,
            SubfolderDock::Bottom => self.bottom,
            SubfolderDock::Left => self.left,
            SubfolderDock::Right => self.right,
        }
    }

    pub fn set(&mut self, dock: SubfolderDock, extent: Option<f32>) {
        let slot = match dock {
            SubfolderDock::Top => &mut self.top,
            SubfolderDock::Bottom => &mut self.bottom,
            SubfolderDock::Left => &mut self.left,
            SubfolderDock::Right => &mut self.right,
        };
        *slot = extent.filter(|e| e.is_finite());
    }
}

/// Smallest band (top / bottom dock): a header and a sliver of covers.
pub const MIN_BAND_HEIGHT: f32 = 120.0;
/// Maximum height a collapsed single-row top/bottom band can be dragged to so expanding always
/// grows meaningfully taller than the collapsed strip.
pub const MAX_COLLAPSED_BAND_HEIGHT: f32 = 260.0;
/// The height of the covers a never-dragged top / bottom panel shows before it scrolls.
pub const AUTO_BAND_MAX: f32 = 400.0;
/// Smallest side panel: one column of covers.
pub const MIN_SIDE_WIDTH: f32 = 200.0;
/// Width of a never-dragged side panel (two columns of covers).
pub const DEFAULT_SIDE_WIDTH: f32 = 300.0;
/// Widest side panel, however wide the window.
pub const MAX_SIDE_WIDTH: f32 = 720.0;
/// What the item grid always keeps: height below / above a band, width beside a side panel.
pub const MIN_GRID_HEIGHT: f32 = 220.0;
pub const MIN_GRID_WIDTH: f32 = 360.0;
/// Width of the collapsed side rail (just the expand button).
pub const COLLAPSED_RAIL_WIDTH: f32 = 52.0;
/// Thickness of the draggable divider.
pub const DIVIDER_THICKNESS: f32 = 5.0;

/// The `(min, max)` extent of the panel for a folder view of `avail_w` × `avail_h` points. The
/// item grid keeps [`MIN_GRID_HEIGHT`] / [`MIN_GRID_WIDTH`] (the divider included) and the
/// maximum is never below the minimum, so a tiny window still gets a usable panel.
pub fn bounds(dock: SubfolderDock, avail_w: f32, avail_h: f32) -> (f32, f32) {
    if dock.is_side() {
        let max = (avail_w - MIN_GRID_WIDTH - DIVIDER_THICKNESS).min(MAX_SIDE_WIDTH);
        (MIN_SIDE_WIDTH, max.max(MIN_SIDE_WIDTH))
    } else {
        let max = avail_h - MIN_GRID_HEIGHT - DIVIDER_THICKNESS;
        (MIN_BAND_HEIGHT, max.max(MIN_BAND_HEIGHT))
    }
}

/// The `(min, max)` height of a collapsed top/bottom subfolder band.
pub fn collapsed_band_bounds(avail_w: f32, avail_h: f32) -> (f32, f32) {
    let (min, max) = bounds(SubfolderDock::Top, avail_w, avail_h);
    (min, max.min(MAX_COLLAPSED_BAND_HEIGHT).max(min))
}

/// The extent to draw for a collapsed top/bottom band, clamped into [`collapsed_band_bounds`].
pub fn resolve_collapsed_band_extent(
    stored: Option<f32>,
    avail_w: f32,
    avail_h: f32,
) -> Option<f32> {
    let (min, max) = collapsed_band_bounds(avail_w, avail_h);
    stored.filter(|e| e.is_finite()).map(|e| e.clamp(min, max))
}

/// The extent after dragging a collapsed top/bottom band divider.
pub fn dragged_collapsed_band_extent(
    dock: SubfolderDock,
    start: f32,
    delta: f32,
    avail_w: f32,
    avail_h: f32,
) -> f32 {
    let signed = if dock.leads() { delta } else { -delta };
    let (min, max) = collapsed_band_bounds(avail_w, avail_h);
    (start + signed).clamp(min, max)
}

/// The extent to draw, clamped into [`bounds`]. A side panel that was never dragged is
/// [`DEFAULT_SIDE_WIDTH`]; a band that was never dragged is `None`: it sizes itself to its
/// covers (up to [`AUTO_BAND_MAX`]).
pub fn resolve_extent(
    dock: SubfolderDock,
    stored: Option<f32>,
    avail_w: f32,
    avail_h: f32,
) -> Option<f32> {
    let (min, max) = bounds(dock, avail_w, avail_h);
    let stored = stored.filter(|e| e.is_finite());
    if dock.is_side() {
        Some(stored.unwrap_or(DEFAULT_SIDE_WIDTH).clamp(min, max))
    } else {
        stored.map(|e| e.clamp(min, max))
    }
}

/// The extent after dragging the divider `delta` points to the right / down from `start`: a
/// leading panel (top / left) grows with the pointer, a trailing one (bottom / right) shrinks.
pub fn dragged_extent(
    dock: SubfolderDock,
    start: f32,
    delta: f32,
    avail_w: f32,
    avail_h: f32,
) -> f32 {
    let signed = if dock.leads() { delta } else { -delta };
    let (min, max) = bounds(dock, avail_w, avail_h);
    (start + signed).clamp(min, max)
}

/// Columns of covers across a panel with `inner_w` points of room: side panels pack small
/// covers (one to four), bands use the strip's wider ones.
pub fn columns(dock: SubfolderDock, inner_w: f32, gap: f32, band_min_col_w: f32) -> usize {
    if dock.is_side() {
        let fit = ((inner_w + gap) / (SIDE_MIN_COL_W + gap)).floor() as usize;
        fit.clamp(1, 4)
    } else {
        let fit = ((inner_w + gap) / (band_min_col_w + gap)).floor() as usize;
        fit.clamp(2, 12)
    }
}

/// Narrowest cover in a side panel.
pub const SIDE_MIN_COL_W: f32 = 120.0;

#[cfg(test)]
mod tests {
    use super::*;
    use SubfolderDock::*;

    #[test]
    fn bounds_keep_room_for_the_grid_and_never_invert() {
        let (min, max) = bounds(Top, 1200.0, 800.0);
        assert_eq!(min, MIN_BAND_HEIGHT);
        assert_eq!(max, 800.0 - MIN_GRID_HEIGHT - DIVIDER_THICKNESS);
        let (min, max) = bounds(Left, 1200.0, 800.0);
        assert_eq!(min, MIN_SIDE_WIDTH);
        assert_eq!(
            max,
            (1200.0 - MIN_GRID_WIDTH - DIVIDER_THICKNESS).min(MAX_SIDE_WIDTH)
        );
        // A very wide window still caps the side panel.
        assert_eq!(bounds(Right, 4000.0, 800.0).1, MAX_SIDE_WIDTH);
        // A tiny window never gives max < min.
        for dock in SubfolderDock::ALL {
            let (min, max) = bounds(dock, 200.0, 100.0);
            assert!(max >= min, "{dock:?}");
        }
    }

    #[test]
    fn a_never_dragged_band_sizes_itself_and_a_side_panel_uses_its_default() {
        assert_eq!(resolve_extent(Top, None, 1200.0, 800.0), None);
        assert_eq!(resolve_extent(Bottom, None, 1200.0, 800.0), None);
        assert_eq!(
            resolve_extent(Left, None, 1200.0, 800.0),
            Some(DEFAULT_SIDE_WIDTH)
        );
        assert_eq!(
            resolve_extent(Right, None, 1200.0, 800.0),
            Some(DEFAULT_SIDE_WIDTH)
        );
        // A window too narrow for the default clamps it.
        assert_eq!(
            resolve_extent(Left, None, 600.0, 800.0),
            Some(600.0 - MIN_GRID_WIDTH - DIVIDER_THICKNESS)
        );
    }

    #[test]
    fn a_stored_size_is_clamped_to_the_window() {
        assert_eq!(resolve_extent(Top, Some(300.0), 1200.0, 800.0), Some(300.0));
        // Shrunk window: a stored 500 pt band clamps to what the window allows.
        assert_eq!(
            resolve_extent(Bottom, Some(500.0), 1200.0, 600.0),
            Some(600.0 - MIN_GRID_HEIGHT - DIVIDER_THICKNESS)
        );
        assert_eq!(
            resolve_extent(Top, Some(5.0), 1200.0, 800.0),
            Some(MIN_BAND_HEIGHT)
        );
        assert_eq!(
            resolve_extent(Left, Some(10.0), 1200.0, 800.0),
            Some(MIN_SIDE_WIDTH)
        );
        // A non-finite stored size is ignored.
        assert_eq!(
            resolve_extent(Left, Some(f32::NAN), 1200.0, 800.0),
            Some(DEFAULT_SIDE_WIDTH)
        );
        assert_eq!(resolve_extent(Top, Some(f32::NAN), 1200.0, 800.0), None);
    }

    #[test]
    fn the_stored_size_returns_when_the_window_grows_back() {
        // Clamping never rewrites the stored size, so a shrink-then-grow round trip is lossless.
        let stored = Some(500.0);
        let small = resolve_extent(Top, stored, 1200.0, 600.0).unwrap();
        assert!(small < 500.0);
        assert_eq!(resolve_extent(Top, stored, 1200.0, 900.0), Some(500.0));
    }

    #[test]
    fn dragging_grows_leading_panels_and_shrinks_trailing_ones() {
        assert_eq!(dragged_extent(Top, 200.0, 50.0, 1200.0, 800.0), 250.0);
        assert_eq!(dragged_extent(Left, 300.0, -40.0, 1200.0, 800.0), 260.0);
        assert_eq!(dragged_extent(Bottom, 200.0, 50.0, 1200.0, 800.0), 150.0);
        assert_eq!(dragged_extent(Right, 300.0, -40.0, 1200.0, 800.0), 340.0);
    }

    #[test]
    fn dragging_clamps_at_both_ends() {
        assert_eq!(
            dragged_extent(Top, 200.0, -900.0, 1200.0, 800.0),
            MIN_BAND_HEIGHT
        );
        assert_eq!(
            dragged_extent(Top, 200.0, 900.0, 1200.0, 800.0),
            800.0 - MIN_GRID_HEIGHT - DIVIDER_THICKNESS
        );
        assert_eq!(
            dragged_extent(Right, 300.0, 900.0, 1200.0, 800.0),
            MIN_SIDE_WIDTH
        );
        assert_eq!(
            dragged_extent(Right, 300.0, -900.0, 1200.0, 800.0),
            (1200.0 - MIN_GRID_WIDTH - DIVIDER_THICKNESS).min(MAX_SIDE_WIDTH)
        );
    }

    #[test]
    fn columns_reflow_for_the_shape() {
        assert_eq!(columns(Left, 172.0, 14.0, 172.0), 1);
        assert_eq!(columns(Left, 272.0, 14.0, 172.0), 2);
        assert_eq!(columns(Right, 2000.0, 14.0, 172.0), 4);
        assert_eq!(columns(Top, 100.0, 14.0, 172.0), 2);
        assert_eq!(columns(Top, 1200.0, 14.0, 172.0), 6);
        assert_eq!(columns(Bottom, 9000.0, 14.0, 172.0), 12);
    }

    #[test]
    fn sizes_are_stored_per_side() {
        let mut sizes = SubfolderSizes::default();
        for dock in SubfolderDock::ALL {
            assert_eq!(sizes.get(dock), None);
        }
        sizes.set(Left, Some(333.0));
        sizes.set(Bottom, Some(180.0));
        assert_eq!(sizes.get(Left), Some(333.0));
        assert_eq!(sizes.get(Bottom), Some(180.0));
        assert_eq!(sizes.get(Top), None);
        sizes.set(Left, None);
        assert_eq!(sizes.get(Left), None);
        sizes.set(Top, Some(f32::INFINITY));
        assert_eq!(sizes.get(Top), None, "non-finite sizes are never stored");
    }

    #[test]
    fn sizes_and_dock_survive_a_json_round_trip_and_old_files() {
        let mut sizes = SubfolderSizes::default();
        sizes.set(Right, Some(412.5));
        let json = serde_json::to_string(&(Right, sizes)).unwrap();
        let (dock, back): (SubfolderDock, SubfolderSizes) = serde_json::from_str(&json).unwrap();
        assert_eq!(dock, Right);
        assert_eq!(back, sizes);
        assert_eq!(serde_json::to_string(&Bottom).unwrap(), "\"bottom\"");
        // A file from before the feature has neither field; a partial one fills the rest.
        let partial: SubfolderSizes = serde_json::from_str("{\"left\": 250.0}").unwrap();
        assert_eq!(partial.left, Some(250.0));
        assert_eq!(partial.top, None);
    }
}
