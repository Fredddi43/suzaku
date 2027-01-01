//! Docked desktop top chrome above the media grid (D34, D38).
//!
//! Two docked rows, mounted as static children of `.main-panel` (see `main.rs`) so they take
//! real layout space above the scrolling grid:
//!
//! - the **main toolbar** (`TOOLBAR_HEIGHT`, 42 pt). The window has no OS titlebar
//!   (`rune::Titlebar` in `main.rs`): this row is the window's titlebar band. It is a
//!   `.window_drag()` region, so dragging any empty part of it moves the window and a double
//!   click maximizes or restores it; its controls keep their presses. Rune draws the window's
//!   own controls over the band (macOS traffic lights, the Windows and GNOME caption buttons),
//!   and the row pads itself clear of them with `Cx::chrome_insets()`. On it: Back / Forward
//!   (the real navigation history in `DesktopState::nav_back` / `nav_forward`), the clickable
//!   folder-path breadcrumb with a live item count, the inline search field, the 4-way layout
//!   switcher, the Captions and Subfolders toggles, the zoom slider, the sort cycle, and the
//!   filter-strip / Quick Switcher (wide toolbars) / pair-mobile / theme / assistant / inspector
//!   toggles;
//! - the **filter strip** (`FILTER_BAR_HEIGHT`, 34 pt, toggled by `state.filter_bar_open`):
//!   colour-coded chips for colour, media type, rating, orientation, unseen / favourites and
//!   subfolders, the `+ Filter` popover button, a `Clear` chip while anything is active, and
//!   the sort readout.
//!
//! Every control that changes the live query resets scroll to the top and calls
//! [`DesktopState::refresh_live_query`], so the continuous grid follows the chrome immediately.
//!
//! The toolbar adapts to the width the docked side panels leave it ([`Density`]): it drops the
//! zoom slider, then the sort label, the theme button with the captions toggle, and finally
//! the layout switcher, so the pane toggles never slide under a dock.

use std::time::Duration;

use phoenix_core::{FolderId, MediaKind, SortDir, SortKey};
use rune::{
    Align, Color, Cx, Drag, El, Key, KeyEvent, Phase, ScrollSpec, Side, TextEdit, TextStyle,
    Transition, Tx, col, el, icon, row, text, text_input,
};

use crate::assets;
use crate::sidebar::format_count;
use crate::state::{
    ActiveView, ColorFilterBucket, DesktopState, LayoutMode, OrientationFilter, SearchSuggestion,
    SearchSuggestionKind, SettingsTab,
};
use crate::theme as ui;
use crate::theme::{
    FILTER_BAR_HEIGHT, PhoenixTheme, TOOLBAR_HEIGHT, TYPE_BODY, TYPE_BODY_MEDIUM,
    TYPE_BODY_SEMIBOLD, TYPE_CONTROL, TYPE_META, TYPE_META_MEDIUM, TYPE_META_TABULAR, TYPE_MICRO,
    TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD, TYPE_MICRO_TABULAR, rgba, tag_pill_palette,
};

/// Compact desktop navigation button box (`30 × 30`).
const NAV_BUTTON: f32 = 30.0;
const NAV_RADIUS: f32 = ui::RADIUS_CONTROL;
/// Height shared by every toolbar control, so the row reads as one optical line.
const CONTROL_HEIGHT: f32 = ui::CONTROL_HEIGHT;
const CONTROL_RADIUS: f32 = ui::RADIUS_CONTROL;
/// Crisp 18 px glyphs on the toolbar toggles and the nav / layout / sort / zoom controls.
const TOGGLE_ICON: f32 = ui::ICON_TOOL;
const TOOLBAR_ICON: f32 = ui::ICON_TOOL;
/// Responsive search field width bounds (scales smoothly with toolbar width).
const SEARCH_WIDE_WIDTH: f32 = 340.0;
const SEARCH_WIDTH: f32 = 112.0;
const SEARCH_MEDIUM_WIDTH: f32 = 112.0;
const SEARCH_COMPACT_WIDTH: f32 = 140.0;
/// The narrowest the search field gets.
const SEARCH_MIN_WIDTH: f32 = 104.0;
/// Below this width the field drops its scope dropdown (the placeholder needs the room: a
/// 104 pt field with the dropdown showed `Sea`); the dropdown returns when the field expands.
const SEARCH_SCOPE_MIN_WIDTH: f32 = 130.0;
/// In the Micro toolbar (the smallest window, both side panes docked) an idle search is a
/// single `30 × 30` button, so the breadcrumb and the controls keep their room; it expands into
/// the field on press or `Ctrl+F`.
const SEARCH_BUTTON: f32 = 30.0;
/// Normal and compact horizontal margins and item gap for the main toolbar.
const TOOLBAR_PAD_L: f32 = 10.0;
const TOOLBAR_PAD_R: f32 = 12.0;
const TOOLBAR_COMPACT_PAD_L: f32 = 6.0;
const TOOLBAR_COMPACT_PAD_R: f32 = 6.0;
const TOOLBAR_COMPACT_GAP: f32 = 3.0;
/// Footprint reserved from `usable` when the sidebar is collapsed and its controls move into the toolbar.
const COLLAPSED_SIDEBAR_EXTRA: f32 = 148.0;
/// What the Micro toolbar's fixed parts take: padding, the nav pair, the right-hand controls.
/// An expanded search field takes the rest.
const MICRO_FIXED_W: f32 = 10.0 + 12.0 + 62.0 + 160.0 + 18.0;
const SEARCH_CLEAR: f32 = 18.0;
/// Search-field width from which the image-search button is drawn inside it.
const SEARCH_IMAGE_MIN_WIDTH: f32 = 200.0;
const SEARCH_MAX_LEN: usize = 200;
/// The search text: 13 px on an 18 px line, centred vertically inside the field's inner box.
const SEARCH_TEXT: TextStyle = TextStyle {
    line_height: 18.0,
    ..TYPE_BODY
};
/// Panel width at which the full ancestor breadcrumb path and wide search field expand.
const WIDE_PANEL: f32 = 1080.0;
/// Panel widths at which the toolbar steps down a [`Density`].
const FULL_PANEL: f32 = 840.0;
const MEDIUM_PANEL: f32 = 740.0;
const COMPACT_TOOLBAR: f32 = 640.0;
const TIGHT_TOOLBAR: f32 = 520.0;
/// Main-panel widths at which the filter strip steps down: below `STRIP_WIDE` it drops the
/// sort readout, below `STRIP_LABELS` the media-type and orientation chips go icon-only, and
/// below `STRIP_TIGHT` it drops the square and favourites chips and shortens the subfolders chip.
const STRIP_WIDE: f32 = 1120.0;
const STRIP_LABELS: f32 = 820.0;
const STRIP_TIGHT: f32 = 720.0;
/// Main-panel width from which the strip has its own `Camera` button. Below it the button would push
/// the active-filter chips out of sight; `+ Add` still offers Camera / EXIF. Measured on the panel
/// alone, so that setting a camera filter never unmounts the button its popover hangs from.
const STRIP_CAMERA: f32 = 930.0;
/// Main-panel width the strip keeps free for the active-filter chips / `Clear` before it
/// drops every button to icon-only.
/// Below this panel width the `Subfolders` chip is its icon and switch only.
const STRIP_SUBFOLDERS_LABEL: f32 = 560.0;
const STRIP_PINNED_ROOM: f32 = 150.0;
const STRIP_CLEAR_ROOM: f32 = 70.0;
/// One layout-switcher segment inside the 28 pt segmented well (`24 × 24`).
/// Flat filter chip height inside the 34 pt filter strip.
const CHIP_HEIGHT: f32 = 24.0;
const CHIP_ICON: f32 = crate::theme::ICON_INLINE;
/// Zoom slider rail width, thumb diameter and step-button box.
const ZOOM_TRACK_W: f32 = 38.0;
const ZOOM_THUMB: f32 = 11.0;
const ZOOM_STEP: f32 = 20.0;
/// Vertical centring offset of the thumb on the `3 pt` rail: `(3 - 11) / 2`.
const ZOOM_THUMB_OFFSET: f32 = -4.0;
/// The grid column range the zoom slider spans (`DesktopState::set_grid_columns` clamps to it).
const MIN_COLUMNS: u32 = 2;
const MAX_COLUMNS: u32 = 10;
const CRUMB_MAX_W: f32 = 180.0;
/// The current segment's narrowest width in the Micro toolbar (it then ends in `…`).
const CRUMB_COMPACT_MIN_W: f32 = 96.0;
/// The `…` ancestry button never narrows below this (a squeezed one drew `..`).
const CRUMB_MORE_W: f32 = 30.0;
/// Usable toolbar width from which a focused search field expands.
const SEARCH_FOCUS_MIN_USABLE: f32 = 560.0;
/// Focused search field width bounds.
const SEARCH_FOCUSED_MIN_WIDTH: f32 = 220.0;
const SEARCH_FOCUSED_MAX_WIDTH: f32 = 420.0;
/// Usable toolbar width from which plugin toolbar actions get their own menu button.
const PLUGIN_ACTIONS_MIN_USABLE: f32 = 1080.0;

/// How much of the toolbar fits the panel, from everything down to the bare minimum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Density {
    /// Search, nav and the pane toggles only (no layout switcher).
    Micro,
    /// Adds the layout switcher; drops the captions / subfolders toggles.
    Tight,
    /// Adds the captions / subfolders toggles and the pair / theme buttons; icon-only sort.
    Compact,
    /// Everything but the zoom slider.
    Medium,
    Full,
}

impl Density {
    fn for_width(width: f32) -> Self {
        if width >= FULL_PANEL {
            Self::Full
        } else if width >= MEDIUM_PANEL {
            Self::Medium
        } else if width >= COMPACT_TOOLBAR {
            Self::Compact
        } else if width >= TIGHT_TOOLBAR {
            Self::Tight
        } else {
            Self::Micro
        }
    }

    /// Named breadcrumb segments that fit beside the controls at this usable width.
    /// Keeps 1 named segment (`[...] > Current`) while `Density::Full` mounts the full control
    /// strip below 960 pt so an intermediate parent link never collapses to 0 pt (`[...] > >`).
    fn max_crumbs(self, usable: f32) -> usize {
        if usable >= 1360.0 {
            5
        } else if usable >= 1180.0 {
            4
        } else if usable >= 1060.0 {
            3
        } else if usable >= 960.0 {
            2
        } else {
            1
        }
    }

    fn search_width(self, usable: f32, focused: bool) -> f32 {
        let base = self.search_width_unfocused(usable, focused);
        // A focused field grows so a typed query is readable (not ~6 characters), as long as
        // the toolbar has room to give.
        if focused && usable >= SEARCH_FOCUS_MIN_USABLE {
            base.clamp(SEARCH_FOCUSED_MIN_WIDTH, SEARCH_FOCUSED_MAX_WIDTH)
        } else {
            base
        }
    }

    fn search_width_unfocused(self, usable: f32, focused: bool) -> f32 {
        let cap = if focused { 420.0 } else { SEARCH_WIDE_WIDTH };
        match self {
            Self::Full => ((usable - 660.0) * 0.55).clamp(SEARCH_WIDTH, cap),
            Self::Medium => ((usable - 520.0) * 0.42).clamp(SEARCH_MEDIUM_WIDTH, 260.0),
            Self::Compact => SEARCH_COMPACT_WIDTH,
            Self::Tight => SEARCH_MIN_WIDTH,
            Self::Micro => (usable - MICRO_FIXED_W).clamp(SEARCH_MIN_WIDTH, 200.0),
        }
    }
}

/// Where the window's own controls sit over the toolbar, already reduced to the part that
/// overlaps the main panel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ToolbarInsets {
    leading: f32,
    trailing: f32,
    compact_title: bool,
    right_width: Option<f32>,
}

/// The docked top chrome: the 42 pt toolbar (the window's titlebar band) over the 34 pt filter
/// strip (hidden while `state.filter_bar_open` is off).
pub fn header_view(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    let mut insets = toolbar_insets(state, cx.chrome_insets());
    insets.compact_title = crate::grid::compact_heading(state, cx.window_size().1);
    // The controls are independent of the path, so measuring their actual
    // footprint cannot feed back into their own width. The folded sidebar
    // already reserves its extra controls in the tier calculation below.
    if !state.sidebar_collapsed {
        insets.right_width = cx.layout_size("header-right").map(|size| size[0]);
    }
    let panel = panel_width(state, cx.window_size().0);
    // The collapsed rail returns two controls to the leading edge, plus Import
    // at higher densities. Reserve these before selecting breadcrumb/search tiers.
    let extra = if state.sidebar_collapsed {
        COLLAPSED_SIDEBAR_EXTRA
    } else {
        0.0
    };
    let usable = panel - insets.leading - insets.trailing - extra;
    let density = Density::for_width(usable);
    let wide = usable >= WIDE_PANEL;
    let mut chrome = col()
        .key("header-bar")
        .w_full()
        .instant_changes()
        .child(toolbar_row(state, theme, density, wide, usable, insets));
    if state.filter_bar_open {
        chrome = chrome.child(filter_bar(state, theme, panel));
    } else if filters_active(state) {
        // Never leave the user silently filtered when the filter bar is collapsed: show a sleek
        // active-filters ribbon with one-click × removal pills + Clear all.
        chrome = chrome.child(active_filters_ribbon(state, theme));
    }
    if state.extra.scope.visual_meaning
        && let Some(note) = &state.semantic_note
    {
        chrome = chrome.child(semantic_hint_banner(state, note, theme));
    }
    chrome
}

/// Clean non-blocking hint strip shown below the search bar when `Visual meaning` is enabled
/// but SigLIP2 is not yet installed or has not indexed images yet.
fn semantic_hint_banner(state: &DesktopState, note: &str, theme: &PhoenixTheme) -> El {
    let mut bar = row()
        .key("header-semantic-hint")
        .w_full()
        .px(12.0)
        .py(5.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .fill(theme.surface_elevated)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(
            text(note.to_string())
                .font(TYPE_MICRO)
                .color(theme.text_secondary)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        );
    if !state.siglip2_ready() {
        bar = bar.child(
            el().key("header-semantic-open-settings")
                .h(22.0)
                .px(8.0)
                .radius(5.0)
                .center()
                .role("button")
                .label("Open AI Settings")
                .focusable(true)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .on_press(|s: &mut DesktopState| s.open_siglip2_settings())
                .child(
                    text("AI Settings")
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.accent),
                ),
        );
    }
    bar
}

/// The width the docked main panel actually has: the window minus the sidebar, resize handles,
/// right-hand docked studio sheets, and main-dock horizontal chassis insets.
fn panel_width(state: &DesktopState, window_w: f32) -> f32 {
    crate::main_panel_span(state, window_w).1
}

/// The window controls' footprint inside the toolbar: the leading controls (macOS traffic
/// lights) only reach it past any left-docked panels, and the trailing ones (Windows / GNOME
/// caption buttons) only while no right-hand panel is docked between the toolbar and the window
/// edge.
fn toolbar_insets(state: &DesktopState, chrome: rune::ChromeInsets) -> ToolbarInsets {
    let left_groups = state
        .prefs
        .panel_docks
        .groups_on(crate::panel_dock::DockEdge::Left, |p| p.is_open(state));
    let left_w: f32 = left_groups
        .iter()
        .map(|g| {
            g.iter()
                .map(|p| p.current_width(state))
                .fold(0.0_f32, f32::max)
        })
        .sum();
    let has_right = !state
        .prefs
        .panel_docks
        .groups_on(crate::panel_dock::DockEdge::Right, |p| p.is_open(state))
        .is_empty();
    let leading = (chrome.leading - left_w).max(0.0);
    let trailing = if has_right {
        0.0
    } else {
        chrome.trailing.max(0.0)
    };
    ToolbarInsets {
        leading,
        trailing,
        compact_title: false,
        right_width: None,
    }
}

// ── Row 1: main toolbar / titlebar band ───────────────────────────────────────────────────

fn toolbar_row(
    state: &DesktopState,
    theme: &PhoenixTheme,
    density: Density,
    wide: bool,
    usable: f32,
    insets: ToolbarInsets,
) -> El {
    let nav = insets
        .compact_title
        .then(|| crate::grid::sibling_nav(state, theme))
        .flatten()
        .map(|nav| nav.fill(theme.sidebar));
    let relock_folder = active_relock_folder(state);
    let lock_label = state.tr("lock.lock_folder");
    let lock_compact = density <= Density::Tight;
    let lock_w = match relock_folder {
        Some(_) if lock_compact => NAV_BUTTON,
        Some(_) => {
            let label_w = rune::text::measure(lock_label, &[], TYPE_META_MEDIUM, None).0;
            // Leading/trailing 8 pt padding + 14 pt lock icon + 5 pt gap + 2 pt border.
            label_w + ui::ICON_INLINE + 5.0 + 16.0 + 2.0
        }
        None => 0.0,
    };
    let stepper = if nav.is_some() { 50.0 } else { 0.0 };
    let right_density = controls_density(density, usable, state.search_focused);
    let right_gap = if density <= Density::Tight { 3.0 } else { 5.0 };
    let controls = insets
        .right_width
        .unwrap_or_else(|| estimate_right_controls_width(state, right_density, usable, right_gap));
    let collapsed_leading = if state.sidebar_collapsed {
        // menu_button (28) + sidebar-collapse (30)
        28.0 + CONTROL_HEIGHT
    } else {
        0.0
    };
    let row_usable = usable
        + if state.sidebar_collapsed {
            COLLAPSED_SIDEBAR_EXTRA
        } else {
            0.0
        };
    let history = 2.0 * NAV_BUTTON + 2.0;

    let chrome_for = |compact_chrome: bool, has_nav: bool, has_crumb: bool| -> f32 {
        let pad = if compact_chrome {
            TOOLBAR_COMPACT_PAD_L + TOOLBAR_COMPACT_PAD_R
        } else {
            TOOLBAR_PAD_L + TOOLBAR_PAD_R
        };
        let gap = if compact_chrome {
            TOOLBAR_COMPACT_GAP
        } else {
            ui::GAP_INLINE
        };
        let leading_count = if state.sidebar_collapsed { 2_usize } else { 0 };
        let mid_count = usize::from(has_nav)
            + if has_crumb {
                1 + usize::from(nav.is_some()) + usize::from(relock_folder.is_some())
            } else {
                0
            };
        // Always mounted: spacer, search, right_controls.
        let items = leading_count + mid_count + 3;
        let gaps = items.saturating_sub(1) as f32;
        pad + 4.0 + gaps * gap
    };

    let room_for = |compact_chrome: bool, search_w: f32, has_nav: bool| -> f32 {
        row_usable
            - chrome_for(compact_chrome, has_nav, true)
            - collapsed_leading
            - controls
            - search_w
            - stepper
            - lock_w
            - CRUMB_COMPACT_MIN_W
    };

    // Progressive narrow-width budget: keep Back/Forward visible by tightening horizontal
    // margins/gaps and collapsing an unfocused search field to its 30×30 icon button earlier
    // before ever dropping history navigation.
    let full_search_w = density.search_width(usable, state.search_focused);
    let mut search_idle = search_is_idle(state, density);
    let mut compact_chrome = false;

    if !search_idle && !state.search_focused && room_for(false, full_search_w, true) < history {
        compact_chrome = true;
        if room_for(true, full_search_w, true) < history {
            search_idle = true;
        }
    }

    let search = if search_idle {
        SEARCH_BUTTON
    } else {
        full_search_w
    };

    // Only an actively edited search takes the title's room at narrow widths when both cannot fit.
    let hide_crumb_for_search = state.search_focused
        && (density == Density::Micro
            || (density <= Density::Compact && room_for(true, search, true) < history));

    if hide_crumb_for_search {
        let focused_normal_room =
            row_usable - chrome_for(false, true, false) - collapsed_leading - controls - search;
        if focused_normal_room < history {
            compact_chrome = true;
        }
    } else if !compact_chrome && room_for(false, search, true) < history {
        compact_chrome = true;
    }

    let room = room_for(compact_chrome, search, true);
    let compact_path = density <= Density::Compact && room < history + CRUMB_MORE_W + 14.0;
    // Drop Back/Forward only as a last resort when even tightened margins/gaps + collapsed
    // unfocused search + compact breadcrumb genuinely cannot fit without clipping right controls.
    let show_nav = if hide_crumb_for_search {
        let focused_room = row_usable
            - chrome_for(compact_chrome, true, false)
            - collapsed_leading
            - controls
            - search;
        focused_room >= history
    } else {
        room >= history
    };

    let crumb_min_w = if show_nav {
        CRUMB_COMPACT_MIN_W
    } else {
        let room_no_nav = room_for(compact_chrome, search, false);
        if room_no_nav >= 0.0 {
            CRUMB_COMPACT_MIN_W
        } else {
            (CRUMB_COMPACT_MIN_W + room_no_nav).max(48.0)
        }
    };

    let (pad_l, pad_r, row_gap) = if compact_chrome {
        (
            TOOLBAR_COMPACT_PAD_L,
            TOOLBAR_COMPACT_PAD_R,
            TOOLBAR_COMPACT_GAP,
        )
    } else {
        (TOOLBAR_PAD_L, TOOLBAR_PAD_R, ui::GAP_INLINE)
    };

    let mut r = row()
        .key("header-toolbar")
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .pl(pad_l + insets.leading)
        .pr(pad_r + insets.trailing)
        .gap(row_gap)
        .center_y()
        .fill(theme.sidebar)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        // The custom titlebar: empty toolbar chrome moves the window, a double click there
        // maximizes / restores it, and the controls inside keep their own presses.
        .window_drag()
        // Children are fixed-width, so a panel narrower than the toolbar clips instead of
        // sliding the pane toggles under a dock.
        .clip_rounded(0.0);
    // When the sidebar is hidden (collapsed to 0px), show the Show Sidebar toggle right here in
    // the toolbar leading edge — zero wasted vertical rail!
    if state.sidebar_collapsed {
        // With no sidebar there is no brand row, so the app menu lives here at the window's
        // top-left instead.
        r = r.child(crate::app_menu::menu_button(state, theme));
        r = r.child(icon_button(
            "sidebar-collapse",
            &assets::SIDEBAR_LEFT,
            "Show sidebar",
            false,
            |s: &mut DesktopState| s.sidebar_collapsed = false,
            theme,
        ));
    }
    if show_nav {
        r = r.child(nav_group(state, theme));
    }
    if !hide_crumb_for_search {
        let space = usable - stepper - lock_w;
        let path = if compact_path && state.active_folder.is_some() {
            // The title itself opens the path when a separate ellipsis would crowd it.
            let title = state
                .active_folder
                .and_then(|id| state.folder(id))
                .map(|f| f.name.clone())
                .unwrap_or_default();
            row()
                .key("header-breadcrumb")
                .min_w(crumb_min_w)
                .shrink()
                .center_y()
                .child(
                    row()
                        .key("header-crumb-more")
                        .min_w(crumb_min_w)
                        .shrink()
                        .h(CONTROL_HEIGHT)
                        .center_y()
                        .no_window_drag()
                        .role("button")
                        .label("Show full folder path")
                        .focusable(true)
                        .focus_ring(2.0, 1.0, theme.selection)
                        .radius(ui::RADIUS_SMALL)
                        .hover_fill(theme.hover)
                        .on_press(|s: &mut DesktopState| {
                            s.crumb_popover_open = !s.crumb_popover_open
                        })
                        .child(current_crumb(title, theme, crumb_min_w)),
                )
        } else {
            let limit = density.max_crumbs(space);
            let mut segments = crumbs(state, limit);
            // A short parent often fits even at the narrowest path tier.
            // The ellipsis already knows the hidden ancestor. No second walk.
            if let [Crumb::Ellipsis(hidden), current] = segments.as_slice()
                && insets.right_width.is_some()
                && room > history
            {
                let link = |s: &str| rune::text::measure(s, &[], TYPE_BODY, None).0 + 8.0;
                let space = room - history;
                if let Some(parent) = hidden.and_then(|id| state.folder(id))
                    && parent.parent_id.is_none()
                {
                    let saved = if compact_chrome {
                        0.0
                    } else {
                        (ui::GAP_INLINE - TOOLBAR_COMPACT_GAP) * 5.0
                    };
                    let parent_w = link(&parent.name) + 2.0 * 14.0;
                    let root = if parent_w + link("All Items") <= space {
                        "All Items"
                    } else {
                        "All"
                    };
                    let needed = parent_w + link(root);
                    if needed <= space + saved {
                        if needed > space {
                            r = r.gap(TOOLBAR_COMPACT_GAP);
                        }
                        segments = vec![
                            Crumb::Root(root.into()),
                            Crumb::Folder(parent.id, parent.name.clone()),
                            current.clone(),
                        ];
                    }
                } else if hidden.is_none() && link("All Items") + 14.0 <= space {
                    segments[0] = Crumb::Root("All Items".into());
                }
            }
            breadcrumb(state, theme, segments, crumb_min_w)
        };
        r = r.child(path).children(nav).children(
            relock_folder.map(|fid| lock_folder_button(fid, lock_label, lock_compact, theme)),
        );
    }
    r.child(el().key("header-spacer").min_w(4.0).h(1.0).grow(1.0))
        .child(if search_idle {
            search_button(state, theme)
        } else {
            search_field(state, theme, density, wide, usable)
        })
        .child(right_controls(
            state,
            theme,
            right_density,
            usable,
            right_gap,
        ))
}

/// Conservative first-pass width estimate for `right_controls` before Rune reports its measured
/// width (and when the sidebar is collapsed).
fn estimate_right_controls_width(
    state: &DesktopState,
    density: Density,
    usable: f32,
    gap: f32,
) -> f32 {
    let library_tools = state.sidebar_collapsed;
    let zoomable = !matches!(
        state.active_view,
        ActiveView::Duplicates | ActiveView::Board
    ) && (state.active_view == ActiveView::SetsGrid
        || state.layout_mode != LayoutMode::List);
    // View button (~52) + divider (1) + Filters (30) + two inter-item gaps.
    let mut w = 83.0 + 2.0 * gap;
    let item = 30.0 + gap;
    if zoomable && density >= Density::Full {
        w += 94.0 + gap;
    }
    if library_tools && density >= Density::Full && usable >= 960.0 {
        w += item;
    }
    if density >= Density::Compact {
        w += item;
    }
    if density >= Density::Tight {
        if library_tools {
            // Import pill (~79 + gap) + Settings (30 + gap).
            w += 79.0 + gap + item;
        }
        if usable >= PLUGIN_ACTIONS_MIN_USABLE {
            w += item;
            if !toolbar_plugin_actions(state).is_empty() {
                w += item;
            }
        }
        if library_tools && density >= Density::Medium {
            w += item;
        }
        // Pane divider (1 + gap).
        w += 1.0 + gap;
    }
    if density >= Density::Medium || state.viewer_pane_open {
        w += item;
    }
    let micro_toolbar = usable < TIGHT_TOOLBAR;
    if !micro_toolbar || state.assistant_open {
        w += item;
    }
    // Inspector toggle (30 + gap).
    w += item;
    if !micro_toolbar {
        // Pin divider (1 + gap) + Always-on-top toggle (30 + gap).
        w += 1.0 + gap + item;
    }
    w
}

/// Active folder that is password-protected (directly or via an ancestor) and currently unlocked,
/// so the toolbar offers an in-view `Lock Folder` action.
fn active_relock_folder(state: &DesktopState) -> Option<FolderId> {
    if state.tags_browser_open
        || state.trash_view
        || !matches!(
            state.active_view,
            ActiveView::SetDetail | ActiveView::SetsGrid
        )
    {
        return None;
    }
    state
        .active_folder
        .filter(|&fid| state.can_relock_folder(fid))
}

/// Compact in-view button for re-locking an unlocked password-protected folder (or subfolder).
fn lock_folder_button(folder_id: FolderId, label: &str, compact: bool, theme: &PhoenixTheme) -> El {
    let label_str = label.to_string();
    if compact {
        return el()
            .key("header-lock-folder")
            .size(NAV_BUTTON, CONTROL_HEIGHT)
            .shrink_by(0.0)
            .radius(CONTROL_RADIUS)
            .continuous_corners()
            .center()
            .role("button")
            .label(label_str.clone())
            .help(label_str)
            .focusable(true)
            .press_scale(0.96)
            .no_window_drag()
            .fill(theme.ctl)
            .hover_fill(theme.ctl_strong)
            .border(1.0, theme.border)
            .focus_ring(2.0, 1.0, theme.selection)
            .on_press(move |s: &mut DesktopState| s.lock_folder_again(folder_id))
            .child(icon(&assets::LOCK, ui::ICON_INLINE).color(theme.accent));
    }
    row()
        .key("header-lock-folder")
        .h(CONTROL_HEIGHT)
        .px(8.0)
        .gap(5.0)
        .shrink_by(0.0)
        .center_y()
        .radius(CONTROL_RADIUS)
        .continuous_corners()
        .role("button")
        .label(label_str.clone())
        .help(label_str.clone())
        .focusable(true)
        .press_scale(0.96)
        .no_window_drag()
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(move |s: &mut DesktopState| s.lock_folder_again(folder_id))
        .child(icon(&assets::LOCK, ui::ICON_INLINE).color(theme.accent))
        .child(
            text(label_str)
                .key("header-lock-folder-label")
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary),
        )
}

/// Whether the Micro toolbar shows the search as its collapsed button: the field is not focused
/// (a query that is applied stays visible as the button's active state).
fn search_is_idle(state: &DesktopState, density: Density) -> bool {
    density == Density::Micro && !state.search_focused
}

/// The collapsed search: a magnifier button that opens (and focuses) the field. With a query
/// applied it is accented and says what is searched.
fn search_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let query = state.search_query.trim();
    let active = !query.is_empty();
    el().key("header-search")
        .size(SEARCH_BUTTON, SEARCH_BUTTON)
        .radius(CONTROL_RADIUS)
        .continuous_corners()
        .center()
        .role("button")
        .label(if active {
            format!("Search library (searching “{query}”)")
        } else {
            "Search library".to_string()
        })
        .help(if active {
            format!("Searching “{query}” (Ctrl+F to edit)")
        } else {
            "Search (Ctrl+F)".to_string()
        })
        .focusable(true)
        .press_scale(0.96)
        .no_window_drag()
        .fill(if active { theme.selrow } else { theme.ctl })
        .border(
            1.0,
            if active {
                theme.accent.alpha(0.6)
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(theme.ctl_strong)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(|s: &mut DesktopState, tx: &mut Tx| {
            s.search_focused = true;
            s.search_autocomplete_open = true;
            s.search_ac_navigated = false;
            s.refresh_search_ac_cache();
            tx.focus_when_shown("header-search-input", false);
        })
        .child(icon(&assets::SEARCH, TOOLBAR_ICON).color(if active {
            theme.accent
        } else {
            theme.text_secondary
        }))
}

/// While a focused search field expands on a narrow toolbar, the secondary controls (layout
/// switcher, captions, theme…) step aside so the field's extra width never pushes the pane
/// toggles off the panel; they return as soon as the field loses focus.
fn controls_density(density: Density, usable: f32, search_focused: bool) -> Density {
    if search_focused && usable >= SEARCH_FOCUS_MIN_USABLE && density < Density::Medium {
        Density::Micro
    } else {
        density
    }
}

/// Back / forward over the real navigation history: compact `28 × 28` square buttons.
fn nav_group(state: &DesktopState, theme: &PhoenixTheme) -> El {
    row()
        .key("header-nav")
        .gap(2.0)
        .center_y()
        .child(nav_button(
            "header-back",
            &assets::ARROW_LEFT,
            "Back",
            state.can_navigate_back().then_some(navigate_back),
            theme,
        ))
        .child(nav_button(
            "header-forward",
            &assets::ARROW_RIGHT,
            "Forward",
            state.can_navigate_forward().then_some(navigate_forward),
            theme,
        ))
}

fn nav_button(
    key: &'static str,
    glyph: &'static rune::Icon,
    label: &'static str,
    on_press: Option<fn(&mut DesktopState)>,
    theme: &PhoenixTheme,
) -> El {
    let mut button = el()
        .key(key)
        .size(NAV_BUTTON, NAV_BUTTON)
        .radius(NAV_RADIUS)
        .continuous_corners()
        .center()
        .role("button")
        .label(label)
        .help(label)
        .press_scale(0.96)
        .focusable(on_press.is_some())
        .focus_ring(2.0, 1.0, theme.selection);
    if let Some(on_press) = on_press {
        button = button
            .hover_fill(theme.hover)
            .press_fill(theme.ctl_strong)
            .on_press(on_press);
    } else {
        // A disabled button is still part of the titlebar band: it must not move the window.
        button = button.no_window_drag();
    }
    button.disabled(on_press.is_none()).child(
        icon(glyph, TOOLBAR_ICON)
            .key(format!("{key}-glyph"))
            .color(if on_press.is_some() {
                theme.text_secondary
            } else {
                theme.text_tertiary
            }),
    )
}

/// Back one step in the navigation history (button and `Alt+Left`).
pub(crate) fn navigate_back(state: &mut DesktopState) {
    if state.can_navigate_back() {
        state.navigate_back();
        after_history_step(state);
    }
}

/// Forward one step in the navigation history (button and `Alt+Right`).
pub(crate) fn navigate_forward(state: &mut DesktopState) {
    if state.can_navigate_forward() {
        state.navigate_forward();
        after_history_step(state);
    }
}

/// A history step restores `search_query`; the search field's edit buffer follows it so the
/// field never shows a stale query.
fn after_history_step(state: &mut DesktopState) {
    if state.search_edit.text != state.search_query {
        state.search_edit = TextEdit::new(state.search_query.clone());
    }
    state.hovered_set = None;
}

/// Opens the library-wide `All Items` view as a new history entry, leaving any folder scope or
/// smart view behind.
fn open_all_items(state: &mut DesktopState) {
    state.cancel_board_crop();
    state.push_nav_history();
    state.active_view = ActiveView::AllItems;
    state.active_folder = None;
    state.filter.folder_id = None;
    clear_smart_views(state);
    state.hovered_set = None;
    reset_scroll(state);
    refilter(state);
}

/// Drops the smart-view scope (Trash, Untagged, Unsorted, a smart folder).
fn clear_smart_views(state: &mut DesktopState) {
    state.trash_view = false;
    state.untagged_only = false;
    state.unsorted_only = false;
    state.tags_browser_open = false;
    state.active_smart_folder = None;
    state.active_tag_group = None;
}

fn reset_scroll(state: &mut DesktopState) {
    state.viewport.first_row = 0;
    state.viewport.sub_row_offset = 0.0;
}

// ── Breadcrumb ────────────────────────────────────────────────────────────────────────────

/// One breadcrumb segment: a folder on the active path, the library root, or `…`.
#[derive(Clone, Debug, PartialEq)]
enum Crumb {
    Root(String),
    Folder(FolderId, String),
    /// Collapsed middle segments; a press opens the nearest hidden ancestor (`None`: the
    /// library root).
    Ellipsis(Option<FolderId>),
}

/// The active location as breadcrumb segments, root first, the current location last, with at
/// most `max` named segments (the middle collapses into `…`).
fn crumbs(state: &DesktopState, max: usize) -> Vec<Crumb> {
    let folder_view = matches!(
        state.active_view,
        ActiveView::SetDetail | ActiveView::SetsGrid
    );
    let mut path = Vec::new();
    if folder_view && let Some(active) = state.active_folder {
        let mut cursor = Some(active);
        // Bounded walk: a malformed parent cycle cannot hang the view.
        while let Some(id) = cursor {
            if path.len() >= 64 || path.iter().any(|(seen, _)| *seen == id) {
                break;
            }
            let Some(folder) = state.folder(id) else {
                break;
            };
            path.push((folder.id, folder.name.clone()));
            cursor = folder.parent_id;
        }
        path.reverse();
    }

    let mut named = vec![Crumb::Root(root_title(state, !path.is_empty()))];
    named.extend(path.into_iter().map(|(id, name)| Crumb::Folder(id, name)));
    let max = max.max(1);
    if named.len() <= max {
        return named;
    }
    // Keep the head of the path while there is room for it, then `…`, then the tail:
    // `Root › first › … › parent › current`, `Root › … › parent › current`, `… › current`.
    let head = match max {
        0..=2 => 0,
        3 => 1,
        _ => 2,
    };
    let tail = max - head;
    let nearest_hidden = match &named[named.len() - tail - 1] {
        Crumb::Folder(id, _) => Some(*id),
        _ => None,
    };
    let mut out: Vec<Crumb> = named[..head].to_vec();
    out.push(Crumb::Ellipsis(nearest_hidden));
    out.extend(named[named.len() - tail..].iter().cloned());
    out
}

/// The root segment's title: `All Items` above a folder path, otherwise the name of the
/// library-wide view that is open.
fn root_title(state: &DesktopState, has_path: bool) -> String {
    if has_path {
        return state.tr("nav.all_items").to_string();
    }
    if state.active_view == ActiveView::Duplicates {
        return state.tr("nav.duplicates").to_string();
    }
    if state.active_view == ActiveView::Board {
        return state
            .active_board()
            .map_or_else(|| "Moodboard".to_string(), |b| b.name.clone());
    }
    if state.trash_view {
        return state.tr("nav.trash").to_string();
    }
    if state.untagged_only {
        return state.tr("nav.untagged").to_string();
    }
    if state.unsorted_only {
        return state.tr("nav.unsorted").to_string();
    }
    if let Some(id) = state.active_smart_folder.as_deref() {
        return state
            .smart_folders
            .iter()
            .find(|preset| preset.id == id)
            .map_or_else(
                || state.tr("nav.smart_folders").to_string(),
                |preset| preset.name.clone(),
            );
    }
    if let Some(gid) = state.active_tag_group {
        return state
            .tag_group(gid)
            .map_or_else(|| "Tag Group".to_string(), |g| g.name.clone());
    }
    match state.active_view {
        ActiveView::SetsGrid => state.tr("nav.folders").to_string(),
        _ => state.tr("nav.all_items").to_string(),
    }
}

/// The live count of the grid's query (shown in the bottom status bar, never beside the
/// breadcrumb, so a long folder name is never cut off by it).
pub(crate) fn count_readout(state: &DesktopState) -> String {
    if state.active_view == ActiveView::Duplicates {
        let groups = u32::try_from(state.duplicate_groups.len()).unwrap_or(u32::MAX);
        return plural(groups, "group", "groups");
    }
    if state.active_view == ActiveView::Board {
        let count = u32::try_from(state.visible_board_item_count()).unwrap_or(u32::MAX);
        let zoom_pct = state
            .active_board()
            .map_or(100, |b| (b.viewport_zoom * 100.0).round() as u32);
        return format!("{} · {zoom_pct}%", plural(count, "item", "items"));
    }
    if state.active_view == ActiveView::SetsGrid {
        return sets_grid_count_readout(state);
    }
    let folder = state
        .active_folder
        .filter(|_| state.active_view != ActiveView::AllItems)
        .and_then(|id| state.folder(id));
    let listed = state.matching_items();
    let items = if state.live_library.is_some() || listed > 0 {
        listed
    } else if let Some(folder) = folder {
        folder.item_count.max(listed)
    } else {
        state.total_items.max(listed)
    };
    let text = plural(items, "item", "items");
    // Only the first-paint page of the query is in: the true count is still being collected.
    if state.matching_is_partial() {
        return format!("{}+ items…", format_count(items));
    }
    // Subtle in-flight hint while an off-thread library query is running.
    if state.loading_query {
        format!("{text}…")
    } else {
        text
    }
}

/// The folder-grid readout, matching the status bar: the open parent's subfolder count and
/// its item count (the library's at the top level), never the leftover item query's count.
fn sets_grid_count_readout(state: &DesktopState) -> String {
    let (sets, items) = match state.active_folder {
        Some(id) => {
            let sets = state
                .folder_meta
                .get(&id)
                .map(|meta| meta.set_count)
                .filter(|count| *count > 0)
                .unwrap_or_else(|| {
                    u32::try_from(state.child_folder_ids(Some(id)).len()).unwrap_or(u32::MAX)
                });
            let items = state
                .folder(id)
                .map(|folder| folder.item_count)
                .filter(|count| *count > 0)
                .unwrap_or(state.total_items);
            (sets, items)
        }
        None => (
            u32::try_from(state.child_folder_ids(None).len()).unwrap_or(u32::MAX),
            state.total_items,
        ),
    };
    format!(
        "{} · {}",
        plural(sets, "set", "sets"),
        plural(items, "item", "items")
    )
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{} {}", format_count(n), if n == 1 { one } else { many })
}

/// `All Items › Photography › Travel`: every ancestor segment is a link that opens
/// that folder (`DesktopState::open_folder_generic`); the current location is semibold.
fn breadcrumb(
    state: &DesktopState,
    theme: &PhoenixTheme,
    segments: Vec<Crumb>,
    current_min_w: f32,
) -> El {
    let last = segments.len() - 1;
    let mut row_el = row()
        .key("header-breadcrumb")
        .h(CONTROL_HEIGHT)
        .gap(2.0)
        .items_center()
        .min_w(0.0)
        .shrink();

    for (index, crumb) in segments.into_iter().enumerate() {
        if index > 0 {
            row_el = row_el.child(
                icon(&assets::CARET_RIGHT, 10.0)
                    .key(format!("header-crumb-caret-{index}"))
                    .color(theme.text_tertiary),
            );
        }
        let current = index == last;
        row_el = row_el.child(match crumb {
            Crumb::Ellipsis(target) => el()
                .key("header-crumb-more")
                .h(24.0)
                .min_w(CRUMB_MORE_W)
                .shrink_by(0.0)
                .px(7.0)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .center()
                .role("button")
                .label("Show full folder path")
                .help("Hover or click to view full folder ancestry")
                .focusable(true)
                .fill(if state.crumb_popover_open {
                    theme.selrow
                } else {
                    theme.ctl
                })
                .hover_fill(theme.ctl_strong)
                .border(
                    1.0,
                    if state.crumb_popover_open {
                        theme.accent.alpha(0.55)
                    } else {
                        theme.border
                    },
                )
                .hover_delays(Duration::from_millis(120), Duration::from_millis(260))
                .on_hover_change(|s: &mut DesktopState, hovered: bool, _tx| {
                    if hovered {
                        s.crumb_popover_open = true;
                        s.filter_popover_open = false;
                    }
                })
                .on_press(move |s: &mut DesktopState| {
                    s.crumb_popover_open = false;
                    match target {
                        Some(id) => s.open_folder_generic(id),
                        None => open_all_items(s),
                    }
                })
                .child(
                    text("…")
                        .key("header-crumb-more-label")
                        .font(TYPE_BODY_SEMIBOLD)
                        .color(theme.text_secondary),
                ),
            Crumb::Root(title) if current => current_crumb(title, theme, current_min_w),
            Crumb::Folder(_, name) if current => current_crumb(name, theme, current_min_w),
            Crumb::Root(title) => {
                crumb_link("header-crumb-root".to_string(), title, theme).on_press(open_all_items)
            }
            Crumb::Folder(id, name) => crumb_link(format!("header-crumb-{}", id.0), name, theme)
                .on_press(move |s: &mut DesktopState| s.open_folder_generic(id)),
        });
    }

    row_el
}

fn current_crumb(title: String, theme: &PhoenixTheme, min_w: f32) -> El {
    let tip = title.clone();
    text(title)
        .key("header-title")
        .font(TYPE_BODY_SEMIBOLD)
        .color(theme.text_primary)
        .px(4.0)
        .min_w(min_w)
        .max_w(CRUMB_MAX_W * 1.5)
        .help(tip)
        .truncate()
        .shrink()
}

fn crumb_link(key: String, title: String, theme: &PhoenixTheme) -> El {
    el().key(key.clone())
        .h(22.0)
        .px(4.0)
        .radius(4.0)
        .center_y()
        .role("button")
        .label(title.clone())
        .focusable(true)
        .min_w(0.0)
        .max_w(CRUMB_MAX_W)
        .shrink()
        .hover_fill(theme.hover)
        .focus_ring(2.0, 1.0, theme.selection)
        .child(
            text(title)
                .key(format!("{key}-label"))
                .font(TYPE_BODY)
                .color(theme.text_secondary)
                .min_w(0.0)
                .truncate(),
        )
}

// ── Inline live search ───────────────────────────────────────────────────────────────────

/// The responsive inline live search field (`header-search`) bound to `state.search_edit`.
/// Scales dynamically with window width and drives instant tag/folder/operator autocomplete.
fn search_field(
    state: &DesktopState,
    theme: &PhoenixTheme,
    density: Density,
    wide: bool,
    usable: f32,
) -> El {
    let width = density.search_width(usable, state.search_focused);
    let focused = state.search_focused;
    let min_width = if focused && usable >= SEARCH_FOCUS_MIN_USABLE {
        SEARCH_FOCUSED_MIN_WIDTH
    } else {
        SEARCH_MIN_WIDTH
    };
    let mut field = row()
        .key("header-search")
        .w(width)
        .min_w(min_width.min(width))
        .max_w(if focused { 440.0 } else { 380.0 })
        .shrink()
        .h(CONTROL_HEIGHT)
        .pl(10.0)
        .pr(6.0)
        .gap(7.0)
        .radius(9.0)
        .continuous_corners()
        .center_y()
        .fill(if focused {
            theme.surface_elevated
        } else {
            theme.ctl
        })
        .hover_fill(if focused {
            theme.surface_elevated
        } else {
            theme.ctl_strong
        })
        .border(1.0, if focused { theme.accent } else { theme.border })
        // No room for the caret below `SEARCH_SCOPE_MIN_WIDTH`: the magnifier alone is the
        // scope button then, so the scope stays reachable at every width.
        .child(crate::header_menus::scope_button(
            state,
            theme,
            width < SEARCH_SCOPE_MIN_WIDTH,
        ))
        .children((state.extra.scope.visual_meaning && wide).then(|| {
            el().key("header-visual-meaning-pill")
                .h(18.0)
                .px(6.0)
                .radius(4.0)
                .center()
                .role("button")
                .label("Visual meaning search active")
                .help("Click to turn off Visual meaning search")
                .focusable(true)
                .fill(theme.accent.alpha(0.14))
                .hover_fill(theme.accent.alpha(0.22))
                .on_press(|s: &mut DesktopState| s.toggle_visual_meaning())
                .child(
                    text(if state.semantic_busy {
                        "Visual…"
                    } else {
                        "Visual"
                    })
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(theme.accent),
                )
        }))
        .child(
            text_input(&state.search_edit, SEARCH_TEXT)
                .key("header-search-input")
                .single_line()
                .max_len(SEARCH_MAX_LEN)
                .h(CONTROL_HEIGHT - 2.0)
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .label(state.tr("toolbar.search_library"))
                .placeholder(
                    if wide {
                        state.tr("toolbar.search_full_placeholder")
                    } else {
                        state.tr("toolbar.search_placeholder")
                    },
                    theme.text_tertiary,
                )
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(theme.accent.alpha(0.25))
                .on_edit(|s: &mut DesktopState| &mut s.search_edit)
                .on_focus_change(|s: &mut DesktopState, is_focused: bool, _tx| {
                    s.search_focused = is_focused;
                    if is_focused {
                        s.search_autocomplete_open = true;
                        s.search_ac_index = 0;
                        s.search_ac_navigated = false;
                        s.crumb_popover_open = false;
                        // Usage counts for ranking the tag suggestions (a no-op once loaded).
                        s.ensure_tag_stats();
                        s.refresh_search_ac_cache();
                    }
                })
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.search_query.clone_from(&s.search_edit.text);
                    s.search_autocomplete_open = true;
                    s.search_ac_index = 0;
                    s.search_ac_navigated = false;
                    s.refresh_search_ac_cache();
                    refilter(s);
                })
                .on_input_key(search_input_key),
        );

    // The image-search button needs room; narrower search fields reach it from the command
    // palette ("Search by image").
    if width >= SEARCH_IMAGE_MIN_WIDTH {
        field = field.child(crate::header_menus::image_search_button(state, theme));
    }
    if !state.search_query.is_empty() {
        field = field.child(clear_search_button(state, theme));
    } else if !focused && wide {
        field = field.child(
            el().key("header-search-hint")
                .h(18.0)
                .px(5.0)
                .radius(4.0)
                .center()
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(
                    text("/")
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.text_tertiary),
                ),
        );
    }
    field
}

/// Handles Up/Down/Tab/Enter/Escape inside the toolbar search box to drive instant autocomplete.
/// Enter ONLY applies a suggestion when the user explicitly arrowed into the dropdown; otherwise
/// Enter commits the user's free-text query without hijacking it into a folder jump!
fn search_input_key(state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return false;
    }
    state.refresh_search_ac_cache();
    let count = state.search_ac_cache.len();
    match &ev.key {
        Key::Down if state.search_autocomplete_open && count > 0 => {
            if state.search_ac_navigated {
                state.search_ac_index = (state.search_ac_index + 1) % count;
            } else {
                state.search_ac_navigated = true;
                state.search_ac_index = 0;
            }
            true
        }
        Key::Up if state.search_autocomplete_open && count > 0 => {
            if state.search_ac_navigated {
                state.search_ac_index = state.search_ac_index.checked_sub(1).unwrap_or(count - 1);
            } else {
                state.search_ac_navigated = true;
                state.search_ac_index = count - 1;
            }
            true
        }
        Key::Tab if state.search_autocomplete_open && count > 0 => {
            let idx = state.search_ac_index.min(count - 1);
            let picked = state.search_ac_cache[idx].clone();
            state.apply_search_suggestion(&picked);
            state.search_ac_navigated = false;
            state.refresh_search_ac_cache();
            true
        }
        Key::Enter if state.search_autocomplete_open => {
            if state.search_ac_navigated && count > 0 {
                let idx = state.search_ac_index.min(count - 1);
                let picked = state.search_ac_cache[idx].clone();
                state.apply_search_suggestion(&picked);
                state.search_ac_navigated = false;
            } else {
                state.search_autocomplete_open = false;
                state.search_ac_navigated = false;
                refilter(state);
            }
            true
        }
        Key::Escape => {
            if state.search_autocomplete_open {
                state.search_autocomplete_open = false;
                state.search_ac_navigated = false;
                true
            } else if !state.search_query.is_empty() {
                clear_search(state);
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Anchored search autocomplete dropdown showing instant cached grouped tag, folder, and operator
/// matches right beneath `header-search` (zero per-frame 54k-folder scans!).
pub fn search_autocomplete_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let suggestions = &state.search_ac_cache;
    let selected_idx = if suggestions.is_empty() {
        0
    } else {
        state.search_ac_index.min(suggestions.len() - 1)
    };
    let top_rim = if theme.dark {
        rgba(255, 255, 255, 0.16)
    } else {
        rgba(15, 23, 42, 0.10)
    };

    let mut list = col()
        .key("search-ac-list")
        .w_full()
        .max_h(348.0)
        .gap(2.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0);

    if suggestions.is_empty() {
        list = list.child(
            row().w_full().h(36.0).px(10.0).center_y().child(
                text("No matching tags or folders — searching filenames & notes")
                    .font(TYPE_META)
                    .color(theme.text_tertiary)
                    .w_full()
                    .wrap(),
            ),
        );
    } else {
        let mut last_group: Option<&'static str> = None;
        for (idx, sug) in suggestions.iter().enumerate() {
            let group_label = match &sug.kind {
                SearchSuggestionKind::Tag { .. } => "TAGS",
                SearchSuggestionKind::Folder { .. } => "FOLDERS",
                SearchSuggestionKind::Operator { .. } => "SEARCH OPERATORS",
            };
            if last_group != Some(group_label) {
                last_group = Some(group_label);
                list = list.child(
                    row()
                        .key(format!("search-ac-head-{group_label}"))
                        .w_full()
                        .h(22.0)
                        .px(8.0)
                        .center_y()
                        .child(
                            text(group_label)
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.text_tertiary),
                        ),
                );
            }
            let highlighted = state.search_ac_navigated && idx == selected_idx;
            list = list.child(search_ac_row(idx, highlighted, sug.clone(), theme));
        }
    }

    col()
        .key("search-autocomplete")
        .w(380.0)
        .max_w(440.0)
        .padding(6.0)
        .gap(4.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_PANEL)
        .fill(theme.glass_bg)
        .backdrop_blur(22.0)
        .border_gradient(1.0, top_rim, theme.border)
        .shadow(14.0, 36.0, shadow_color(theme))
        .anchored_fit("header-search", Side::Bottom, Align::Start, 6.0)
        .raise()
        .on_hover_change(|s: &mut DesktopState, over: bool, _tx| {
            s.search_ac_hovered = over;
        })
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .child(list)
        .child(
            row()
                .key("search-ac-footer")
                .w_full()
                .h(24.0)
                .px(8.0)
                .center_y()
                .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
                .child(
                    text("↑↓ Select  ·  Tab Complete  ·  ⏎ Apply  ·  Esc Close")
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .w_full()
                        .truncate(),
                ),
        )
}

fn search_ac_row(idx: usize, active: bool, sug: SearchSuggestion, theme: &PhoenixTheme) -> El {
    let picked = sug.clone();
    let mut item = row()
        .key(format!("search-ac-row-{idx}"))
        .w_full()
        .h(32.0)
        .px(8.0)
        .gap(ui::GAP_ROW)
        .radius(7.0)
        .continuous_corners()
        .center_y()
        .role("button")
        .label(sug.label.clone())
        .focusable(true)
        .fill(if active {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if active {
                theme.accent.alpha(0.38)
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(theme.hover)
        .on_press(move |s: &mut DesktopState| {
            s.apply_search_suggestion(&picked);
        });

    if active {
        item = item.child(el().w(2.5).h(14.0).radius(1.25).fill(theme.accent));
    }

    match &sug.kind {
        SearchSuggestionKind::Tag { group, count, .. } => {
            let pal = tag_pill_palette(&sug.label, group, None, theme.dark);
            item = item
                .child(el().size(8.0, 8.0).radius(4.0).fill(pal.dot))
                .child(
                    text(sug.label.clone())
                        .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                        .color(pal.ink)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                );
            if !group.is_empty() {
                item = item.child(
                    text(group.clone())
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                );
            }
            if *count > 0 {
                item = item.child(
                    text(format_count(*count))
                        .font(TYPE_META_TABULAR)
                        .color(theme.text_tertiary),
                );
            }
        }
        SearchSuggestionKind::Folder {
            ancestors, count, ..
        } => {
            item = item
                .child(icon(&assets::FOLDER_SIMPLE, 15.0).color(theme.chip_folder))
                .child(
                    text(sug.label.clone())
                        .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                        .color(theme.text_primary)
                        .min_w(0.0)
                        .truncate(),
                );
            if !ancestors.is_empty() {
                item = item.child(
                    text(format!("in {ancestors}"))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                );
            } else {
                item = item.child(el().grow(1.0));
            }
            item = item.child(
                text(format_count(*count))
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_tertiary),
            );
        }
        SearchSuggestionKind::Operator { insert, hint } => {
            item = item
                .child(
                    row()
                        .h(20.0)
                        .px(6.0)
                        .radius(4.0)
                        .center_y()
                        .fill(theme.ctl)
                        .border(1.0, theme.border)
                        .child(
                            text(insert.clone())
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.accent),
                        ),
                )
                .child(
                    text(hint.clone())
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                );
        }
    }
    item
}

/// Full folder ancestry path popover anchored under the Breadcrumb `…` button (`header-crumb-more`).
/// Reveals every folder from Library Root down to the current folder with clickable one-jump rows.
pub fn crumb_ancestry_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let chain = state.full_folder_ancestry();
    let last = chain.len().saturating_sub(1);
    let top_rim = if theme.dark {
        rgba(255, 255, 255, 0.16)
    } else {
        rgba(15, 23, 42, 0.10)
    };

    let mut rows = col()
        .key("crumb-ancestry-rows")
        .w_full()
        .max_h(340.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());

    for (depth, (target, name, count)) in chain.into_iter().enumerate() {
        let is_current = depth == last;
        let indent = 8.0 + (depth.min(8) as f32) * 12.0;
        let mut r = row()
            .key(format!("crumb-ancestry-row-{depth}"))
            .w_full()
            .h(28.0)
            .pl(indent)
            .pr(8.0)
            .gap(ui::GAP_INLINE)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .center_y()
            .role("button")
            .label(name.clone())
            .focusable(true)
            .fill(if is_current {
                theme.selrow
            } else {
                Color::TRANSPARENT
            })
            .hover_fill(theme.hover)
            .on_press(move |s: &mut DesktopState| {
                s.crumb_popover_open = false;
                match target {
                    Some(id) => s.open_folder_generic(id),
                    None => open_all_items(s),
                }
            });
        if depth > 0 {
            r = r.child(text("└").font(TYPE_MICRO).color(theme.text_tertiary));
        }
        let (row_glyph, row_color) = match target {
            Some(fid) if state.is_folder_locked(fid) => (&assets::LOCK, theme.text_tertiary),
            Some(fid) => {
                let raw_icon = state.folder(fid).and_then(|f| f.icon());
                let glyph = crate::folder_icons::folder_glyph(raw_icon.as_deref(), is_current);
                let color =
                    crate::sidebar::folder_tint_color(state, fid).unwrap_or(if is_current {
                        theme.accent
                    } else {
                        theme.chip_folder
                    });
                (glyph, color)
            }
            None => (
                if is_current {
                    &assets::FOLDER_OPEN
                } else {
                    &assets::FOLDER_SIMPLE
                },
                if is_current {
                    theme.accent
                } else {
                    theme.chip_folder
                },
            ),
        };
        r = r
            .child(icon(row_glyph, 14.0).color(row_color))
            .child(
                text(name)
                    .font(if is_current {
                        TYPE_BODY_MEDIUM
                    } else {
                        TYPE_META_MEDIUM
                    })
                    .color(if is_current {
                        theme.accent
                    } else {
                        theme.text_primary
                    })
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                text(format_count(count))
                    .font(TYPE_MICRO_TABULAR)
                    .color(theme.text_tertiary),
            );
        rows = rows.child(r);
    }

    col()
        .key("crumb-ancestry-popover")
        .min_w(260.0)
        .max_w(380.0)
        .padding(6.0)
        .gap(4.0)
        .radius(10.0)
        .continuous_corners()
        .clip_rounded(10.0)
        .fill(theme.glass_bg)
        .backdrop_blur(22.0)
        .border_gradient(1.0, top_rim, theme.border)
        .shadow(12.0, 30.0, shadow_color(theme))
        .anchored_fit("header-crumb-more", Side::Bottom, Align::Start, 6.0)
        .modal(true, |s: &mut DesktopState| {
            s.crumb_popover_open = false;
        })
        .on_hover_change(|s: &mut DesktopState, hovered: bool, _tx| {
            if !hovered {
                s.crumb_popover_open = false;
            }
        })
        .child(
            row().w_full().h(20.0).px(8.0).center_y().child(
                text("FOLDER PATH")
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(theme.text_tertiary),
            ),
        )
        .child(rows)
}

/// The `18 × 18` clear affordance inside the search field.
fn clear_search_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    el().key("header-search-clear")
        .size(SEARCH_CLEAR, SEARCH_CLEAR)
        .radius(4.0)
        .center()
        .role("button")
        .label(state.tr("toolbar.clear_search"))
        .focusable(true)
        .hover_fill(theme.ctl_strong)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(clear_search)
        .child(icon(&assets::X_MARK, 10.0).color(theme.text_tertiary))
}

fn clear_search(state: &mut DesktopState) {
    state.search_query.clear();
    state.search_edit = TextEdit::default();
    state.search_autocomplete_open = false;
    state.search_ac_index = 0;
    refilter(state);
}

// ── Right-hand desktop controls ──────────────────────────────────────────────────────────

/// Layout switcher, captions toggle, zoom slider, sort, then the filter-strip, theme,
/// settings, assistant and inspector toggles (plus Import when the sidebar is collapsed and
/// Plugins on wide panels / collapsed sidebar; prominent Import and Plugins pills always sit
/// at the top of the sidebar, and Mobile Pairing + Settings sit in the sidebar footer).
fn right_controls(
    state: &DesktopState,
    theme: &PhoenixTheme,
    density: Density,
    usable: f32,
    gap: f32,
) -> El {
    let library_tools = state.sidebar_collapsed;
    let mut row_el = row().key("header-right").gap(gap).center_y();
    let zoomable = !matches!(
        state.active_view,
        ActiveView::Duplicates | ActiveView::Board
    ) && (state.active_view == ActiveView::SetsGrid
        || state.layout_mode != LayoutMode::List);
    if zoomable && density >= Density::Full {
        row_el = row_el.child(zoom_slider(state, theme));
    }
    // One button for layout, thumbnails, sort and what each tile shows (View & Layout popover).
    row_el = row_el.child(crate::header_menus::view_button(state, theme));
    row_el = row_el
        .child(divider("header-divider-filters", theme))
        .child(icon_button(
            "header-filters",
            &assets::SLIDERS,
            state.tr("toolbar.filter_bar"),
            state.filter_bar_open,
            toggle_filter_bar,
            theme,
        ));
    // Only where there is room; Ctrl+J and the command palette reach the switcher at every
    // width. Same budget family as the Plugins button: below it the focused search would push
    // the pane toggles out.
    if library_tools && density >= Density::Full && usable >= 960.0 {
        row_el = row_el.child(icon_button(
            "header-quick-switcher",
            &assets::FOLDER_OPEN,
            "Quick Switcher (Ctrl+J)",
            state.quick_switcher.open,
            |s: &mut DesktopState| s.toggle_quick_switcher(),
            theme,
        ));
    }
    if density >= Density::Compact {
        row_el = row_el.child(icon_button(
            "header-theme",
            &assets::SUN_MOON,
            if state.dark {
                "Light theme"
            } else {
                "Dark theme"
            },
            false,
            |s: &mut DesktopState| {
                s.toggle_theme();
                s.prefs.dark = s.dark;
                s.save_prefs();
            },
            theme,
        ));
    }
    if density >= Density::Tight {
        if state.sidebar_collapsed {
            row_el = row_el.child(
                row()
                    .key("header-import")
                    .h(CONTROL_HEIGHT)
                    .px(9.0)
                    .gap(5.0)
                    .center_y()
                    .radius(ui::RADIUS_CONTROL)
                    .continuous_corners()
                    .role("button")
                    .label("Import files (Ctrl+I)")
                    .help("Import files")
                    .help_keys(["Ctrl", "I"])
                    .focusable(true)
                    .press_scale(0.96)
                    .no_window_drag()
                    .fill(theme.accent.alpha(if theme.dark { 0.18 } else { 0.13 }))
                    .hover_fill(theme.accent.alpha(if theme.dark { 0.28 } else { 0.20 }))
                    .border(1.0, theme.accent.alpha(0.40))
                    .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                        if !s.reject_if_read_only("import files") {
                            s.begin_import(tx);
                        }
                    })
                    .child(icon(&assets::IMPORT, ui::ICON_INLINE).color(theme.accent))
                    .child(
                        text("Import")
                            .font(TYPE_META_MEDIUM)
                            .color(theme.text_primary),
                    ),
            );
        }
        if usable >= PLUGIN_ACTIONS_MIN_USABLE {
            row_el = row_el.child(icon_button(
                "header-actions",
                &crate::actions_ui::ACTIONS_GLYPH,
                "Actions (Ctrl+Shift+K)",
                state.actions.open,
                crate::actions_ui::toggle_actions_panel,
                theme,
            ));
        }
        if usable >= PLUGIN_ACTIONS_MIN_USABLE && !toolbar_plugin_actions(state).is_empty() {
            row_el = row_el.child(icon_button(
                "header-plugin-actions",
                &assets::BOLT,
                "Plugin actions",
                state.plugin_toolbar_menu_open,
                |s: &mut DesktopState| {
                    s.plugin_toolbar_menu_open = !s.plugin_toolbar_menu_open;
                },
                theme,
            ));
        }
        if library_tools && density >= Density::Medium {
            // The Plugins button is a runner: a popover with the plugins that have a panel (the
            // Autotagger, …). Settings → Plugins is its "Manage plugins…" link.
            let plugins_active = state.runner_popover_open || state.runner_panel.is_some();
            row_el = row_el.child(icon_button(
                "header-plugins",
                &assets::PUZZLE,
                "Plugins",
                plugins_active,
                |s: &mut DesktopState| s.toggle_runner_popover(),
                theme,
            ));
        }
        if library_tools {
            row_el = row_el.child(icon_button(
                "header-settings",
                &assets::SETTINGS_GEAR,
                "Settings (Ctrl+,)",
                state.settings_open && state.settings_tab != SettingsTab::Plugins,
                |s: &mut DesktopState| {
                    if s.settings_open && s.settings_tab != SettingsTab::Plugins {
                        s.close_settings();
                    } else {
                        s.open_settings(SettingsTab::General);
                    }
                },
                theme,
            ));
        }
    }
    if density >= Density::Tight {
        row_el = row_el.child(divider("header-divider-panes", theme));
    }
    if density >= Density::Medium || state.viewer_pane_open {
        row_el = row_el.child(icon_button(
            "header-viewer-pane",
            &assets::IMAGE_OUTLINE,
            "Viewer sidebar (V)",
            state.viewer_pane_open,
            |s: &mut DesktopState| {
                s.viewer_pane_open = !s.viewer_pane_open;
                if s.viewer_pane_open {
                    if s.selected_item.is_none()
                        && let Some(first) = s.store.first_id()
                    {
                        s.select_single(first);
                    }
                    s.prefetch_viewer_neighbors();
                } else {
                    s.viewer_video_hovering = false;
                    if !s.any_viewer_open() {
                        crate::viewer::stop_video_player();
                        crate::viewer::edit::clear_grayscale_cache();
                        crate::viewer::clear_font_preview_cache();
                        s.reset_viewer_model3d_state();
                    }
                }
            },
            theme,
        ));
    }
    // The smallest toolbar keeps the Info toggle and the view buttons; the Assistant (an open one
    // keeps its toggle) and Always on Top live in the app menu and the command palette.
    let micro_toolbar = usable < TIGHT_TOOLBAR;
    if !micro_toolbar || state.assistant_open {
        row_el = row_el.child(icon_button(
            "header-assistant",
            &assets::CHAT_PANEL,
            "Assistant",
            state.assistant_open,
            |s: &mut DesktopState| s.toggle_assistant(),
            theme,
        ));
    }
    row_el = row_el.child(icon_button(
        "header-inspector",
        &assets::SIDEBAR_RIGHT,
        "Info panel",
        state.inspector_open,
        |s: &mut DesktopState| s.toggle_inspector(),
        theme,
    ));
    if !micro_toolbar {
        row_el = row_el
            .child(divider("header-divider-pin", theme))
            .child(crate::header_menus::always_on_top_button(state, theme));
    }
    row_el
}

/// Whether a folder (at any depth) is open.
fn in_folder(state: &DesktopState) -> bool {
    state.active_view == ActiveView::SetDetail && state.active_folder.is_some()
}

fn toggle_subfolders(state: &mut DesktopState) {
    reset_scroll(state);
    let next = !state.include_subfolders;
    state.set_include_subfolders(next);
}

fn toggle_filter_bar(state: &mut DesktopState) {
    state.filter_bar_open = !state.filter_bar_open;
}

fn toggle_filter_popover(state: &mut DesktopState) {
    state.open_filter_popover(crate::filter_ui::FilterKind::Add, "filter-chip-add");
}

/// Enabled plugin actions contributed to the toolbar (`PluginCapability::ToolbarAction`):
/// `(plugin id, action id, label)`.
pub fn toolbar_plugin_actions(state: &DesktopState) -> Vec<(String, String, String)> {
    crate::plugins::discover_plugins()
        .iter()
        .filter(|p| {
            p.capabilities
                .contains(&crate::plugins::PluginCapability::ToolbarAction)
                && crate::plugins::enabled(state, p)
        })
        .flat_map(|p| {
            p.actions
                .iter()
                .map(move |a| (p.id.clone(), a.id.clone(), a.label.clone()))
        })
        .collect()
}

/// The compact plugin toolbar-actions menu anchored under `header-plugin-actions`, so any
/// number of plugin buttons never overflows the toolbar.
pub fn plugin_actions_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut list = col()
        .key("plugin-actions-popover")
        .w(240.0)
        .padding(6.0)
        .gap(2.0)
        .radius(10.0)
        .continuous_corners()
        .fill(theme.menu_surface())
        .backdrop_blur(20.0)
        .border(1.0, theme.border)
        .shadow(
            10.0,
            28.0,
            rgba(0, 0, 0, if theme.dark { 0.45 } else { 0.14 }),
        )
        .anchored_fit("header-plugin-actions", Side::Bottom, Align::End, 6.0)
        .modal(true, |s: &mut DesktopState| {
            s.plugin_toolbar_menu_open = false;
        })
        .child(
            text("PLUGIN ACTIONS")
                .px(8.0)
                .py(4.0)
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    for (index, (plugin_id, action_id, label)) in
        toolbar_plugin_actions(state).into_iter().enumerate()
    {
        list = list.child(
            row()
                .key(format!("plugin-action-{index}"))
                .w_full()
                .h(28.0)
                .px(8.0)
                .gap(ui::GAP_ROW)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .center_y()
                .role("button")
                .label(label.clone())
                .focusable(true)
                .press_scale(0.96)
                .hover_fill(theme.hover)
                .child(
                    text(label)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .font(TYPE_CONTROL)
                        .color(theme.text_primary),
                )
                .on_press(move |s: &mut DesktopState| {
                    s.plugin_toolbar_menu_open = false;
                    let result = crate::plugins::run_plugin_action(s, &plugin_id, &action_id);
                    s.status_toast = Some(match result {
                        Ok(msg) => msg,
                        Err(err) => err,
                    });
                }),
        );
    }
    list
}

/// The sort name shown on the toolbar button and in the filter strip's readout.
fn sort_label(state: &DesktopState) -> &'static str {
    let key = match (state.sort_key, state.sort_dir) {
        (SortKey::CreatedAt, SortDir::Desc) => "sort.newest",
        (SortKey::CreatedAt, SortDir::Asc) => "sort.oldest",
        (SortKey::Name, _) => "sort.file_name",
        (SortKey::ModifiedAt, _) => "sort.modified",
        (SortKey::SizeBytes, _) => "sort.size",
        (SortKey::Rating, _) => "sort.rating",
        (SortKey::Random(_), _) => "sort.random",
        (SortKey::ManualFolderOrder, _) => "sort.manual_order",
    };
    state.tr(key)
}

/// Column count slider: `−` / `+` step buttons around a rail whose thumb shows the active
/// grid's effective column count (`MIN_COLUMNS` at the left end, `MAX_COLUMNS` at the right).
/// `−` / ← / dragging left means fewer columns, `+` / → / dragging right means more. Pressing
/// Return or Space on the rail adds one column and wraps back to the fewest.
fn zoom_slider(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let cols = crate::grid::active_columns(state);
    let value = zoom_fraction(cols);
    let filled = ZOOM_TRACK_W * value;
    let thumb_x = (filled - ZOOM_THUMB / 2.0).clamp(0.0, ZOOM_TRACK_W - ZOOM_THUMB);
    row()
        .key("header-zoom")
        .h(CONTROL_HEIGHT)
        .gap(4.0)
        .center_y()
        .no_window_drag()
        .child(zoom_step(
            "header-zoom-out",
            &assets::MINUS,
            "Fewer columns",
            |s: &mut DesktopState| {
                let current = crate::grid::active_columns(s);
                set_columns(s, current.saturating_sub(1));
                s.show_zoom_badge();
            },
            theme,
        ))
        .child(
            el().key("header-zoom-rail")
                .h(CONTROL_HEIGHT)
                .w(ZOOM_TRACK_W)
                .center_y()
                .role("button")
                .label(format!("Columns: {cols}"))
                .focusable(true)
                .focus_ring(2.0, 1.0, theme.selection)
                .help("Drag to set the number of columns")
                // Keyboard: Return / Space add one column (wrapping), ← fewer, → more. (No
                // `on_press`: it would also fire after a pointer press and step past the value
                // the drag just set.)
                .on_key(|s: &mut DesktopState, event: &KeyEvent, _tx: &mut Tx| {
                    let current = crate::grid::active_columns(s);
                    match &event.key {
                        Key::Enter => step_zoom(s),
                        Key::Text(t) if t == " " => step_zoom(s),
                        Key::Left => set_columns(s, current.saturating_sub(1)),
                        Key::Right => set_columns(s, current.saturating_add(1)),
                        _ => return false,
                    }
                    s.show_zoom_badge();
                    true
                })
                // A pointer press jumps the thumb under the pointer and a drag scrubs through
                // the column counts live; the badge shows the value while it moves.
                .on_drag(|s: &mut DesktopState, drag: &mut Drag, _tx: &mut Tx| {
                    if drag.cancelled() {
                        s.zoom_slider_dragging = false;
                        return;
                    }
                    set_columns(s, columns_at(drag.x, drag.w));
                    s.zoom_slider_dragging = !matches!(drag.phase, Phase::Up);
                    s.show_zoom_badge();
                })
                .child(
                    el().key("header-zoom-track")
                        .w(ZOOM_TRACK_W)
                        .h(3.0)
                        .radius(1.5)
                        .fill(theme.ctl_strong)
                        .child(
                            el().key("header-zoom-fill")
                                .absolute(0.0, 0.0)
                                .w(filled)
                                .h(3.0)
                                .radius(1.5)
                                .fill(theme.text_secondary),
                        )
                        .child(
                            el().key("header-zoom-thumb")
                                .pin(Some(thumb_x), Some(ZOOM_THUMB_OFFSET), None, None)
                                .size(ZOOM_THUMB, ZOOM_THUMB)
                                .radius(ZOOM_THUMB / 2.0)
                                .fill(zoom_thumb_fill(theme))
                                .border(1.0, zoom_thumb_border(theme))
                                .shadow(0.0, 2.0, shadow_color(theme)),
                        ),
                ),
        )
        .child(zoom_step(
            "header-zoom-in",
            &assets::PLUS,
            "More columns",
            |s: &mut DesktopState| {
                let current = crate::grid::active_columns(s);
                set_columns(s, current.saturating_add(1));
                s.show_zoom_badge();
            },
            theme,
        ))
}

fn zoom_step(
    key: &'static str,
    glyph: &'static rune::Icon,
    label: &'static str,
    on_press: fn(&mut DesktopState),
    theme: &PhoenixTheme,
) -> El {
    el().key(key)
        .size(ZOOM_STEP, ZOOM_STEP)
        .radius(4.0)
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .hover_fill(theme.hover)
        .press_fill(theme.ctl_strong)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(on_press)
        .child(icon(glyph, 12.0).color(theme.text_secondary))
}

/// The column count under a pointer `x` on a rail `w` points wide (the inverse of
/// [`zoom_fraction`], rounded to the nearest step): the left end is `MIN_COLUMNS`, the right
/// end `MAX_COLUMNS`.
fn columns_at(x: f32, w: f32) -> u32 {
    let value = if w > 0.0 {
        (x / w).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let steps = (MAX_COLUMNS - MIN_COLUMNS) as f32;
    MIN_COLUMNS + (value * steps).round() as u32
}

/// The live column-count pill shown while the zoom slider is dragged or stepped: anchored
/// above the slider thumb, flipping below it when the window's top edge leaves no room. Mount
/// it at the window root so the toolbar's clip never cuts it.
pub fn zoom_badge_view(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    if !(state.zoom_slider_dragging || state.zoom_badge_until_s.is_some()) {
        return None;
    }
    let label = crate::grid::active_columns_label(state);
    let aria_label = if label == "1 col" {
        "1 column".to_string()
    } else {
        label.replace(" cols", " columns")
    };
    Some(
        row()
            .key("zoom-slider-badge")
            .role("status")
            .label(aria_label)
            .h(22.0)
            .px(9.0)
            .center()
            .radius(11.0)
            .continuous_corners()
            .fill(theme.surface_elevated)
            .border(1.0, theme.border)
            .shadow(4.0, 14.0, shadow_color(theme))
            .anchored("header-zoom-thumb", Side::Top, Align::Center, 8.0)
            .raise()
            .child(
                text(label)
                    .key("zoom-slider-badge-text")
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(theme.text_primary),
            ),
    )
}

/// Slider position in `0..=1` for a column count: `MIN_COLUMNS` is the left end (`0.0`),
/// `MAX_COLUMNS` the right end (`1.0`), linear in between.
fn zoom_fraction(columns: u32) -> f32 {
    let columns = columns.clamp(MIN_COLUMNS, MAX_COLUMNS);
    (columns - MIN_COLUMNS) as f32 / (MAX_COLUMNS - MIN_COLUMNS) as f32
}

/// One column more (`more`: smaller thumbnails) or fewer (bigger thumbnails) in the active grid,
/// with the live column badge. The menu entries and shortcuts behind "More Columns"
/// and "Fewer Columns" (`+` always adds columns).
pub(crate) fn zoom_columns(state: &mut DesktopState, more: bool) {
    let cols = crate::grid::active_columns(state);
    set_columns(
        state,
        if more {
            cols.saturating_add(1)
        } else {
            cols.saturating_sub(1)
        },
    );
    state.show_zoom_badge();
}

/// Sets the column count (clamped to the slider's range) and keeps `thumb_scale` in step.
/// `thumb_scale` keeps its meaning (`1.0` = biggest thumbnails, i.e. fewest columns).
pub(crate) fn set_columns(state: &mut DesktopState, columns: u32) {
    state.set_grid_columns(columns.clamp(MIN_COLUMNS, MAX_COLUMNS));
    state.thumb_scale = 1.0 - zoom_fraction(state.grid_columns);
}

/// One press on the rail adds a column, wrapping back to the fewest.
fn step_zoom(state: &mut DesktopState) {
    let current = crate::grid::active_columns(state);
    let next = if current >= MAX_COLUMNS {
        MIN_COLUMNS
    } else {
        current + 1
    };
    set_columns(state, next);
}

fn zoom_thumb_fill(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        theme.on_scrim
    } else {
        theme.surface
    }
}

/// The knob's rim: the faint theme border vanishes around a white knob on the light toolbar, so
/// the light theme gets a clearly visible rim.
fn zoom_thumb_border(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        theme.border
    } else {
        theme.text_secondary.alpha(0.70)
    }
}

/// `1 × 16` hairline separating groups of toolbar controls.
fn divider(key: &'static str, theme: &PhoenixTheme) -> El {
    el().key(key).w(1.0).h(16.0).fill(theme.border)
}

/// A `28 × 28` square icon toggle with a crisp 18 px glyph.
fn icon_button(
    key: &'static str,
    glyph: &'static rune::Icon,
    label: &'static str,
    active: bool,
    on_press: fn(&mut DesktopState),
    theme: &PhoenixTheme,
) -> El {
    el().key(key)
        .size(CONTROL_HEIGHT, CONTROL_HEIGHT)
        .radius(CONTROL_RADIUS)
        .continuous_corners()
        .center()
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .checked(active)
        .press_scale(0.96)
        .fill(if active {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if active {
                theme.border
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(theme.hover)
        .press_fill(theme.ctl_strong)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(on_press)
        .child(
            icon(glyph, TOGGLE_ICON)
                .key(format!("{key}-glyph"))
                .color(if active {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }),
        )
}

// ── Row 2: calm grouped filter strip ──────────────────────────────────────────────────────

/// The filter strip, in hairline-divided groups: the `Color` ghost toggle · a recessed
/// media-type well (`Images | Videos | GIFs`) · a matching orientation well
/// (`Portrait | Landscape | Square`) · the `★ 4+`, `Unseen` and `Favorites` ghost toggles.
/// Ghosts are borderless until on, when they take their category tint (`theme.chip_*`);
/// segments raise onto the elevated surface with a tinted hairline. The pinned right-hand
/// actions carry the `Subfolders` scope switch (inside a folder), `+ Filter`, `Clear` while
/// anything is active, and the sort readout. It steps down with the panel width (`STRIP_*`)
/// so its chips stay inside the panel.
fn filter_bar(state: &DesktopState, theme: &PhoenixTheme, panel: f32) -> El {
    let wide = panel >= STRIP_WIDE;
    let tight = panel < STRIP_TIGHT;
    // Active filters with no button of their own are pinned in front as removable chips, so
    // what is filtering the grid is always visible and one click from gone.
    let pinned = pinned_active_chips(state, theme);
    // Every button of the strip is labelled or none is: labels only when the whole strip plus
    // what shares the row (the active chips, `Clear`) has room, else all go icon-only together
    // (never a half-clipped "Typ"). The sort readout and the chips scroll; the buttons do not.
    let reserve = (if pinned.is_empty() {
        0.0
    } else {
        STRIP_PINNED_ROOM
    }) + (if filters_active(state) {
        STRIP_CLEAR_ROOM
    } else {
        0.0
    });
    let labels = panel - reserve >= STRIP_LABELS;
    // Crisp 1 px hairlines between the logical groups.
    let group_gap = |bar: El, index: usize| -> El { bar.child(group_divider(index, theme)) };

    // The buttons keep their place; a row of active filters only ever grows after them.
    let mut buttons = row()
        .key("header-filter-buttons")
        .h_full()
        .gap(4.0)
        .center_y();
    buttons = buttons.child(color_chip(state, theme, labels));
    buttons = buttons.child(menu_chip(
        "filter-chip-taglist",
        "Tags",
        &assets::TAG_ICON,
        crate::filter_ui::FilterKind::Tags,
        !state.filter.tags.is_empty() || state.untagged_only,
        theme.chip_tag,
        labels,
        theme,
    ));
    buttons = buttons.child(menu_chip(
        "filter-chip-folder",
        "Folder",
        &assets::FOLDER_SIMPLE,
        crate::filter_ui::FilterKind::Folder,
        !state.extra.folders.is_empty(),
        theme.chip_folder,
        labels,
        theme,
    ));
    buttons = group_gap(buttons, 0);
    buttons = buttons.child(menu_chip(
        "filter-chip-shape",
        "Shape",
        &crate::filter_ui::SHAPES,
        crate::filter_ui::FilterKind::Shape,
        state.orientation_filter.is_some() || state.extra.ratio.is_some(),
        theme.chip_shape,
        labels,
        theme,
    ));
    buttons = buttons.child(menu_chip(
        "filter-chip-rated",
        "Rating",
        &assets::STAR_FILLED,
        crate::filter_ui::FilterKind::Rating,
        state.filter.min_rating.is_some() || state.extra.rating_set != 0,
        theme.chip_rating,
        labels,
        theme,
    ));
    buttons = buttons.child(menu_chip(
        "filter-chip-types",
        "Types",
        &assets::IMAGE_OUTLINE,
        crate::filter_ui::FilterKind::Types,
        !state.filter.kinds.is_empty() || !state.filter.extensions.is_empty(),
        theme.chip_type,
        labels,
        theme,
    ));
    if panel >= STRIP_CAMERA {
        buttons = buttons.child(menu_chip(
            "filter-chip-camera",
            "Camera",
            &crate::filter_ui::CAMERA,
            crate::filter_ui::FilterKind::Camera,
            !state.extra.exif.is_empty(),
            theme.chip_type,
            labels,
            theme,
        ));
    }
    buttons = group_gap(buttons, 1);
    // Quiet ghost toggles.
    if !crate::grid::has_collection_strip(state) {
        buttons = buttons.child(unseen_chip(state, theme, labels));
    }
    buttons = buttons.child(favourites_chip(state, theme, labels));

    let mut chips = row()
        .key("header-filter-scroll")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .gap(4.0)
        .center_y()
        .scroll_x()
        .scroll_edge_fade(18.0);
    chips = chips.child(buttons);
    if !pinned.is_empty() {
        chips = chips.child(
            el().key("filter-active-divider")
                .w(1.0)
                .h(14.0)
                .mx(2.0)
                .fill(theme.border),
        );
    }
    for chip in pinned {
        chips = chips.child(chip);
    }

    // Pinned right-side actions stay OUTSIDE the horizontal scroll region so they are never
    // clipped or pushed off-screen at any window width.
    let mut actions = row().key("header-filter-actions").gap(4.0).center_y();
    if in_folder(state) {
        actions = actions
            .child(group_divider(4, theme))
            .child(subfolders_chip(
                state,
                theme,
                !tight && panel >= 900.0,
                panel >= STRIP_SUBFOLDERS_LABEL,
            ));
    }
    actions = actions.child(add_filter_chip(state, theme, labels));
    if filters_active(state) {
        actions = actions.child(clear_chip(theme, labels));
    }
    if wide {
        // The readout is also a button: it opens the View popover, where the sort lives.
        let open = state.filter_ui.menu == Some(crate::header_menus::HeaderMenu::View);
        let readout = format!("Sorted by {}", sort_label(state));
        actions = actions.child(
            row()
                .key("header-sort-readout")
                .h(24.0)
                .px(6.0)
                .ml(2.0)
                .center()
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .role("button")
                .label(readout.clone())
                .help("Change the sort order")
                .focusable(true)
                .focus_ring(2.0, 1.0, theme.selection)
                .press_scale(0.97)
                .hover_fill(theme.hover)
                .on_press(|s: &mut DesktopState| {
                    s.toggle_header_menu(crate::header_menus::HeaderMenu::View);
                })
                .child(text(readout).font(TYPE_MICRO).color(if open {
                    theme.accent
                } else {
                    theme.text_tertiary
                })),
        );
    }

    row()
        .key("header-filter-bar")
        .w_full()
        .h(FILTER_BAR_HEIGHT)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .fill(theme.surface)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(chips)
        .child(actions)
}

/// One filter button of the strip (`Tags`, `Folder`, `Shape`, `Rating`, `Types`): a ghost chip
/// that opens its popover and wears its category tint while that filter is active.
#[allow(clippy::too_many_arguments)]
fn menu_chip(
    key: &'static str,
    label: &'static str,
    glyph: &'static rune::Icon,
    kind: crate::filter_ui::FilterKind,
    active: bool,
    tint: Color,
    show_label: bool,
    theme: &PhoenixTheme,
) -> El {
    let chip = ghost_shell(key, label, active, tint, theme)
        .on_press(move |s: &mut DesktopState| s.open_filter_popover(kind, key))
        .child(icon(glyph, CHIP_ICON - 1.0).color(if active {
            tint
        } else {
            theme.text_secondary
        }));
    if show_label {
        chip.child(chip_label(format!("{key}-label"), label, active, theme))
    } else {
        chip.px(6.0)
    }
}

/// The removable chips of every active filter except the ones whose button already shows its
/// state (colour, unseen, favourites): tags, formats, kinds, shape, rating, the smart-view
/// flags and everything `+` adds.
fn pinned_active_chips(state: &DesktopState, theme: &PhoenixTheme) -> Vec<El> {
    let mut out: Vec<El> = Vec::new();
    for (idx, pred) in state.filter.tags.iter().enumerate() {
        out.push(active_tag_chip(state, idx, pred, theme));
    }
    for (idx, ext) in state.filter.extensions.iter().enumerate() {
        out.push(active_ext_chip(idx, ext, theme));
    }
    for (key, label, kind) in [
        ("fa-kind-image", "Images", MediaKind::Image),
        ("fa-kind-video", "Videos", MediaKind::Video),
        ("fa-kind-gif", "GIFs", MediaKind::AnimatedImage),
        ("fa-kind-other", "Other files", MediaKind::Other),
    ] {
        if state.filter.kinds.contains(&kind) {
            out.push(
                chip_shell(
                    key,
                    &format!("Remove {label} filter"),
                    true,
                    theme.chip_type,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| {
                    toggle_kind(&mut s.filter.kinds, kind);
                    refilter(s);
                })
                .child(chip_label(format!("{key}-label"), label, true, theme))
                .child(icon(&assets::X_MARK, 9.0).color(theme.chip_type)),
            );
        }
    }
    if let Some(orientation) = state.orientation_filter {
        let label = match orientation {
            OrientationFilter::Portrait => "Portrait",
            OrientationFilter::Landscape => "Landscape",
            OrientationFilter::Square => "Square",
        };
        out.push(
            chip_shell(
                "fa-orientation",
                &format!("Remove {label} filter"),
                true,
                theme.chip_shape,
                theme,
            )
            .on_press(|s: &mut DesktopState| {
                s.orientation_filter = None;
                refilter(s);
            })
            .child(chip_label(
                "fa-orientation-label".to_string(),
                label,
                true,
                theme,
            ))
            .child(icon(&assets::X_MARK, 9.0).color(theme.chip_shape)),
        );
    }
    if let Some(min) = state.filter.min_rating {
        let label = if min >= 5 {
            "5★".to_string()
        } else {
            format!("{min}★+")
        };
        out.push(
            chip_shell(
                "fa-rating-min",
                &format!("Remove {label} filter"),
                true,
                theme.chip_rating,
                theme,
            )
            .on_press(|s: &mut DesktopState| {
                s.filter.min_rating = None;
                refilter(s);
            })
            .child(chip_label(
                "fa-rating-min-label".to_string(),
                label,
                true,
                theme,
            ))
            .child(icon(&assets::X_MARK, 9.0).color(theme.chip_rating)),
        );
    }
    if state.untagged_only {
        out.push(untagged_active_chip(theme));
    }
    if state.unsorted_only {
        out.push(unsorted_active_chip(theme));
    }
    out.extend(crate::filter_ui::extra_active_chips(state, theme));
    out
}

/// `Untagged ×`: the removable chip of the untagged-only smart view.
fn untagged_active_chip(theme: &PhoenixTheme) -> El {
    chip_shell(
        "filter-active-untagged",
        "Remove Untagged filter",
        true,
        theme.chip_tag,
        theme,
    )
    .on_press(|s: &mut DesktopState| {
        s.untagged_only = false;
        refilter(s);
    })
    .child(chip_label(
        "filter-active-untagged-label".to_string(),
        "Untagged",
        true,
        theme,
    ))
    .child(icon(&assets::X_MARK, 9.0).color(theme.chip_tag))
}

/// `Unsorted ×`: the removable chip of the unsorted-only smart view.
fn unsorted_active_chip(theme: &PhoenixTheme) -> El {
    chip_shell(
        "filter-active-unsorted",
        "Remove Unsorted filter",
        true,
        theme.chip_folder,
        theme,
    )
    .on_press(|s: &mut DesktopState| {
        s.unsorted_only = false;
        refilter(s);
    })
    .child(chip_label(
        "filter-active-unsorted-label".to_string(),
        "Unsorted",
        true,
        theme,
    ))
    .child(icon(&assets::X_MARK, 9.0).color(theme.chip_folder))
}

/// Re-runs the live query after any filter, sort or search change.
fn refilter(state: &mut DesktopState) {
    state.trigger_semantic_search();
    state.refresh_live_query();
}

/// Whether any filter, color, orientation or search term narrows the grid (drives `Clear`,
/// auto-visible active filter ribbon, empty-state reset, and Esc-to-clear).
pub fn filters_active(state: &DesktopState) -> bool {
    state.filter.unseen_only
        || state.filter.favourite_only
        || state.untagged_only
        || state.unsorted_only
        || state.filter.min_rating.is_some()
        || !state.filter.kinds.is_empty()
        || !state.filter.tags.is_empty()
        || !state.filter.extensions.is_empty()
        || !state.filter.oklab_bins.is_empty()
        || state.orientation_filter.is_some()
        || state.active_color_filter.is_some()
        || state.extra.has_predicates()
        || !state.search_query.is_empty()
}

/// Compact auto-visible ribbon shown whenever `filter_bar_open` is off yet filters are active,
/// ensuring users are never silently filtered without one-click × removal pills.
fn active_filters_ribbon(state: &DesktopState, theme: &PhoenixTheme) -> El {
    // Only the chips scroll; `Clear` stays pinned on the trailing edge.
    let mut bar = row()
        .key("header-active-filters-scroll")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .gap(4.0)
        .center_y()
        .scroll_x()
        .scroll_edge_fade(20.0);

    for chip in pinned_active_chips(state, theme) {
        bar = bar.child(chip);
    }
    if state.active_color_filter.is_some()
        || !state.filter.oklab_bins.is_empty()
        || state.extra.custom_color.is_some()
    {
        bar = bar.child(color_chip(state, theme, true));
    }
    if state.filter.unseen_only && !crate::grid::has_collection_strip(state) {
        bar = bar.child(unseen_chip(state, theme, true));
    }
    if state.filter.favourite_only {
        bar = bar.child(favourites_chip(state, theme, true));
    }
    if !state.search_query.is_empty() {
        let q = state.search_query.clone();
        bar = bar.child(
            chip_shell(
                "filter-chip-active-search",
                &format!("Clear search “{q}”"),
                true,
                theme.accent,
                theme,
            )
            .on_press(clear_search)
            .child(icon(&assets::SEARCH, 10.0).color(theme.accent))
            .child(chip_label(
                "filter-chip-active-search-label".to_string(),
                format!("“{q}”"),
                true,
                theme,
            ))
            .child(icon(&assets::X_MARK, 9.0).color(theme.text_secondary)),
        );
    }
    row()
        .key("header-active-filters-ribbon")
        .w_full()
        .h(FILTER_BAR_HEIGHT)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .fill(theme.surface)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(bar)
        .child(clear_chip(theme, true))
}

/// Human-readable label for a tag filter predicate (`#kyoto`, `−#draft`, `#a | #b`).
fn tag_predicate_label(state: &DesktopState, pred: &phoenix_core::TagPredicate) -> (String, bool) {
    let name_of = |id: phoenix_core::TagId| -> String {
        state
            .tag_catalog
            .get(&id)
            .map(|info| info.name.clone())
            .unwrap_or_else(|| format!("tag {}", id.0))
    };
    match pred {
        phoenix_core::TagPredicate::Has(id) => (format!("#{}", name_of(*id)), false),
        phoenix_core::TagPredicate::Not(id) => (format!("−#{}", name_of(*id)), true),
        phoenix_core::TagPredicate::HasExact(id) => (format!("#{} (exact)", name_of(*id)), false),
        phoenix_core::TagPredicate::NotExact(id) => (format!("−#{} (exact)", name_of(*id)), true),
        phoenix_core::TagPredicate::AnyOf(ids) => {
            let joined = ids
                .iter()
                .take(3)
                .map(|id| format!("#{}", name_of(*id)))
                .collect::<Vec<_>>()
                .join(" | ");
            let label = if ids.len() > 3 {
                format!("{joined} +{}", ids.len() - 3)
            } else {
                joined
            };
            (label, false)
        }
        phoenix_core::TagPredicate::AllOf(ids) => {
            let joined = ids
                .iter()
                .take(3)
                .map(|id| format!("#{}", name_of(*id)))
                .collect::<Vec<_>>()
                .join(" & ");
            let label = if ids.len() > 3 {
                format!("{joined} +{}", ids.len() - 3)
            } else {
                joined
            };
            (label, false)
        }
        phoenix_core::TagPredicate::Untagged => ("Untagged".to_string(), false),
    }
}

/// Removable active tag filter pill (`#kyoto ×`) styled with the same Eagle 10-hue palette as
/// Inspector tags so color recognition transfers 1:1 across panes.
fn active_tag_chip(
    state: &DesktopState,
    index: usize,
    pred: &phoenix_core::TagPredicate,
    theme: &PhoenixTheme,
) -> El {
    let (caption, excluded) = tag_predicate_label(state, pred);
    let is_exact = matches!(
        pred,
        phoenix_core::TagPredicate::HasExact(_) | phoenix_core::TagPredicate::NotExact(_)
    );
    let raw_name = caption
        .trim_start_matches('−')
        .trim_start_matches('=')
        .trim_start_matches('#')
        .trim_end_matches(" (exact)")
        .to_string();
    let group = match pred {
        phoenix_core::TagPredicate::Has(id)
        | phoenix_core::TagPredicate::Not(id)
        | phoenix_core::TagPredicate::HasExact(id)
        | phoenix_core::TagPredicate::NotExact(id) => state
            .tag_catalog
            .get(id)
            .map(|info| info.group.as_str())
            .unwrap_or(""),
        _ => "",
    };
    let pal = if excluded {
        tag_pill_palette("rating:nsfw", "rating", None, theme.dark)
    } else {
        tag_pill_palette(&raw_name, group, None, theme.dark)
    };
    let a11y = format!("Remove tag filter {caption}");
    let help_text = if is_exact {
        format!("{a11y} — exact tag only, child tags are not included (Click to remove)")
    } else {
        format!("{a11y} (Click to remove)")
    };
    el().key(format!("filter-active-tag-{index}"))
        .h(CHIP_HEIGHT)
        .pl(9.0)
        .pr(6.0)
        .gap(4.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label(a11y)
        .help(help_text)
        .focusable(true)
        .checked(true)
        .press_scale(0.96)
        .border(1.0, pal.border)
        .fill(pal.fill)
        .hover_brightness(1.12)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(move |s: &mut DesktopState| {
            if index < s.filter.tags.len() {
                let removed = s.filter.tags.remove(index);
                match removed {
                    phoenix_core::TagPredicate::Has(id)
                    | phoenix_core::TagPredicate::Not(id)
                    | phoenix_core::TagPredicate::HasExact(id)
                    | phoenix_core::TagPredicate::NotExact(id) => {
                        s.clear_matching_toast_filter(crate::state::ToastFilterLink::Tag(id));
                    }
                    _ => {}
                }
                refilter(s);
            }
        })
        .child(
            text(caption)
                .key(format!("filter-active-tag-label-{index}"))
                .font(TYPE_META_MEDIUM)
                .color(pal.ink),
        )
        .child(
            icon(&assets::X_MARK, 10.0)
                .key(format!("filter-active-tag-remove-{index}"))
                .color(pal.ink.alpha(0.75)),
        )
}

/// Removable active file-format/extension filter pill (`PNG ×`).
fn active_ext_chip(index: usize, ext: &str, theme: &PhoenixTheme) -> El {
    let label = ext.to_uppercase();
    let a11y = format!("Remove format filter {label}");
    el().key(format!("filter-active-ext-{index}"))
        .h(CHIP_HEIGHT)
        .pl(8.0)
        .pr(6.0)
        .gap(4.0)
        .radius(CHIP_HEIGHT * 0.5)
        .center()
        .role("button")
        .label(a11y.clone())
        .help(format!("{a11y} (Click to remove)"))
        .focusable(true)
        .checked(true)
        .press_scale(0.96)
        .border(1.0, theme.chip_type.alpha(0.55))
        .fill(theme.chip_type.alpha(0.18))
        .hover_fill(theme.chip_type.alpha(0.28))
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(move |s: &mut DesktopState| {
            if index < s.filter.extensions.len() {
                s.filter.extensions.remove(index);
                refilter(s);
            }
        })
        .child(
            text(label)
                .key(format!("filter-active-ext-label-{index}"))
                .font(TYPE_MICRO_CONTROL)
                .color(theme.text_primary),
        )
        .child(icon(&assets::X_MARK, 9.0).color(theme.chip_type))
}

/// Airy, borderless-at-rest full-pill (`radius(12)`) filter chip: quiet translucent tint at rest
/// (zero boxy 1px rectangle noise!), luminous category-tinted glass pill when active.
fn chip_shell(
    key: &'static str,
    label: &str,
    active: bool,
    tint: Color,
    theme: &PhoenixTheme,
) -> El {
    el().key(key)
        .h(CHIP_HEIGHT)
        .px(6.5)
        .gap(3.5)
        .radius(CHIP_HEIGHT * 0.5)
        .center()
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .checked(active)
        .press_scale(0.96)
        .border(
            1.0,
            if active {
                tint.alpha(0.50)
            } else {
                Color::TRANSPARENT
            },
        )
        .fill(if active {
            chip_fill(true, tint, theme)
        } else {
            theme.ctl
        })
        .hover_fill(if active {
            tint.alpha(0.24)
        } else {
            theme.ctl_strong
        })
        .press_fill(tint.alpha(0.30))
        .focus_ring(2.0, 1.0, theme.selection)
}

/// `1 × 14` hairline between filter-strip groups.
fn group_divider(index: usize, theme: &PhoenixTheme) -> El {
    el().key(format!("filter-group-divider-{index}"))
        .w(1.0)
        .h(14.0)
        .mx(3.0)
        .fill(theme.border)
}

/// The recessed fill of a segmented well: a step darker than the strip in dark themes (the
/// window `bg`), the faint control grey on light.
fn well_fill(theme: &PhoenixTheme) -> Color {
    if theme.dark { theme.bg } else { theme.ctl }
}

/// The resting / active colours of a ghost toggle: `(fill, border)`.
pub(crate) fn ghost_colors(active: bool, tint: Color) -> (Color, Color) {
    if active {
        (tint.alpha(0.16), tint.alpha(0.50))
    } else {
        (Color::TRANSPARENT, Color::TRANSPARENT)
    }
}

/// A borderless ghost toggle: plain icon + text at rest with a subtle hover fill, the tinted
/// capsule only while on.
fn ghost_shell(
    key: &'static str,
    label: &str,
    active: bool,
    tint: Color,
    theme: &PhoenixTheme,
) -> El {
    let (fill, border) = ghost_colors(active, tint);
    chip_shell(key, label, active, tint, theme)
        .fill(fill)
        .border(1.0, border)
        .hover_fill(if active {
            tint.alpha(0.24)
        } else {
            theme.hover
        })
}

fn chip_fill(active: bool, tint: Color, theme: &PhoenixTheme) -> Color {
    if active {
        tint.alpha(0.16)
    } else if theme.dark {
        theme.ctl
    } else {
        theme.surface
    }
}

fn chip_text(active: bool, theme: &PhoenixTheme) -> Color {
    if active {
        theme.text_primary
    } else {
        theme.text_secondary
    }
}

fn chip_label(key: String, label: impl Into<String>, active: bool, theme: &PhoenixTheme) -> El {
    text(label.into())
        .key(key)
        .font(TYPE_MICRO_CONTROL)
        .color(chip_text(active, theme))
}

fn bucket_color(bucket: ColorFilterBucket) -> Color {
    let (r, g, b) = bucket.swatch_rgb();
    rgba(r, g, b, 1.0)
}

/// `Color`: the hue filter. It opens the colour popover (hues, palette, custom colour with a
/// tolerance) and, with a colour set, shows that colour's dot and name.
fn color_chip(state: &DesktopState, theme: &PhoenixTheme, show_label: bool) -> El {
    let active = state.active_color_filter;
    let custom = state.extra.custom_color;
    let has_any_color = active.is_some() || custom.is_some() || !state.filter.oklab_bins.is_empty();
    let label = if let Some(bucket) = active {
        bucket.label().to_string()
    } else if let Some(c) = custom {
        c.hex()
    } else if !state.filter.oklab_bins.is_empty() {
        "Palette".to_string()
    } else {
        "Color".to_string()
    };
    let chip = ghost_shell(
        "filter-chip-color",
        &label,
        has_any_color,
        theme.chip_color,
        theme,
    )
    .on_press(|s: &mut DesktopState| {
        s.open_filter_popover(crate::filter_ui::FilterKind::Color, "filter-chip-color");
    });
    let dot_fill = active
        .map(bucket_color)
        .or_else(|| custom.map(|c| rgba(c.r, c.g, c.b, 1.0)));
    let chip = match dot_fill {
        Some(fill) => chip.child(
            el().key("filter-chip-color-dot")
                .size(9.0, 9.0)
                .radius(4.5)
                .fill(fill)
                .border(1.0, theme.border),
        ),
        None => chip.child(
            icon(&assets::COLOR_WHEEL, CHIP_ICON)
                .key("filter-chip-color-glyph")
                .color(theme.text_secondary),
        ),
    };
    if show_label {
        chip.child(chip_label(
            "filter-chip-color-label".to_string(),
            label,
            has_any_color,
            theme,
        ))
    } else {
        // Icon-only, like every other button of the strip at this width.
        chip.px(6.0)
    }
}

fn toggle_kind(kinds: &mut Vec<MediaKind>, kind: MediaKind) {
    if let Some(pos) = kinds.iter().position(|candidate| *candidate == kind) {
        kinds.remove(pos);
    } else {
        kinds.push(kind);
    }
}

pub(crate) fn toggle_unseen(state: &mut DesktopState) {
    state.filter.unseen_only = !state.filter.unseen_only;
    refilter(state);
}

/// `● Unseen 8`: toggles the unseen-only filter (the count is unseen items in this folder).
fn unseen_chip(state: &DesktopState, theme: &PhoenixTheme, show_label: bool) -> El {
    let on = state.filter.unseen_only;
    // The badge and heading count items in this folder. An unscoped query
    // has no cheap item count, so the library-wide folder count is help only.
    let label = state
        .active_folder
        .and_then(|id| state.folder(id))
        .filter(|f| f.unseen_count > 0)
        .map_or_else(
            || "Unseen".to_owned(),
            |f| format!("Unseen {}", format_count(f.unseen_count)),
        );
    let chip = ghost_shell("header-unseen", &label, on, theme.accent, theme)
        .help(format!(
            "Unseen items · {} folders with unseen items in the library",
            format_count(state.unseen_folder_count())
        ))
        .on_press(toggle_unseen)
        .child(
            el().key("header-unseen-dot")
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(if on {
                    theme.accent
                } else {
                    theme.text_tertiary
                }),
        );
    if show_label {
        chip.child(chip_label(
            "header-unseen-label".to_string(),
            label,
            on,
            theme,
        ))
    } else {
        // The dot alone, in a round capsule (the label and count stay in the tooltip).
        chip.px(8.0)
    }
}

/// `♥ Favorites`: toggles the favorites-only filter.
fn favourites_chip(state: &DesktopState, theme: &PhoenixTheme, show_label: bool) -> El {
    let on = state.filter.favourite_only;
    let chip = ghost_shell(
        "filter-chip-favourites",
        "Favorites",
        on,
        theme.destructive,
        theme,
    )
    .on_press(|s: &mut DesktopState| {
        s.filter.favourite_only = !s.filter.favourite_only;
        refilter(s);
    })
    .child(
        icon(
            if on {
                &assets::HEART_FILLED
            } else {
                &assets::HEART_OUTLINE
            },
            CHIP_ICON - 1.0,
        )
        .color(if on {
            theme.destructive
        } else {
            theme.text_secondary
        }),
    );
    if show_label {
        chip.child(chip_label(
            "filter-chip-favourites-label".to_string(),
            "Favorites",
            on,
            theme,
        ))
    } else {
        chip.px(6.0)
    }
}

/// `Subfolders: On / Off` inside a folder: whether the grid includes every descendant folder's
/// items.
fn subfolders_chip(
    state: &DesktopState,
    theme: &PhoenixTheme,
    full_label: bool,
    show_label: bool,
) -> El {
    let on = state.include_subfolders;
    let a11y = if on {
        "Include subfolder items: On"
    } else {
        "Include subfolder items: Off"
    };
    let help = if on {
        "Showing items from this folder and all its subfolders. Click to show only this folder's own items."
    } else {
        "Showing only this folder's own items. Click to include the items of all its subfolders too."
    };
    // Short form: the switch, the tint and the accessible label carry the on / off state.
    let label = if full_label {
        "Include subfolder items"
    } else {
        "Subfolder items"
    };
    let tint = theme.chip_folder;
    // A scope control, not a filter: a recessed pill with a tiny switch, so it never shouts
    // louder than the active filters beside it.
    el().key("filter-chip-subfolders")
        .h(CHIP_HEIGHT)
        .pl(7.0)
        .pr(5.0)
        .gap(5.0)
        .radius(CHIP_HEIGHT * 0.5)
        .center()
        .role("button")
        .label(a11y)
        .help(help)
        .focusable(true)
        .checked(on)
        .press_scale(0.96)
        // On wears the folder tint (fill, ring and a lit switch); off is the recessed well.
        .fill(if on {
            tint.alpha(0.16)
        } else {
            well_fill(theme)
        })
        .border(1.0, if on { tint.alpha(0.55) } else { theme.border })
        .hover_fill(if on { tint.alpha(0.24) } else { theme.hover })
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(toggle_subfolders)
        .child(icon(&assets::SUBFOLDERS, CHIP_ICON).color(if on {
            tint
        } else {
            theme.text_secondary
        }))
        .children(
            show_label
                .then(|| chip_label("filter-chip-subfolders-label".to_string(), label, on, theme)),
        )
        .child(
            el().key("filter-chip-subfolders-switch")
                .size(18.0, 10.0)
                .radius(5.0)
                .fill(if on {
                    tint.alpha(0.70)
                } else {
                    theme.ctl_strong
                })
                .child(
                    el().key("filter-chip-subfolders-knob")
                        .pin(Some(if on { 9.0 } else { 1.0 }), Some(1.0), None, None)
                        .size(8.0, 8.0)
                        .radius(4.0)
                        .fill(if on {
                            theme.on_accent
                        } else {
                            theme.text_tertiary
                        }),
                ),
        )
}

/// `+`: opens the menu of further filters (date, size, dimensions, duration, note, URL) and
/// stays tinted while any filter popover is open from it.
fn add_filter_chip(state: &DesktopState, theme: &PhoenixTheme, show_label: bool) -> El {
    let open = state.filter_popover_open
        && state.filter_popover_anchor.as_deref() == Some("filter-chip-add");
    chip_shell("filter-chip-add", "Add filter", open, theme.chip_tag, theme)
        .on_press(toggle_filter_popover)
        .child(icon(&assets::PLUS, 10.0).color(if open {
            theme.chip_tag
        } else {
            theme.text_secondary
        }))
        .children(
            show_label.then(|| chip_label("filter-chip-add-label".to_string(), "Add", open, theme)),
        )
}

/// `Clear`: clears every active filter, colour, orientation and search term in one press.
fn clear_chip(theme: &PhoenixTheme, show_label: bool) -> El {
    chip_shell(
        "header-filter-reset",
        "Clear filters",
        false,
        theme.accent,
        theme,
    )
    .on_press(|s: &mut DesktopState| s.clear_all_filters())
    .child(icon(&assets::X_MARK, 10.0).color(theme.text_secondary))
    .children(show_label.then(|| {
        chip_label(
            "header-filter-reset-label".to_string(),
            "Clear",
            false,
            theme,
        )
    }))
}

fn shadow_color(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.30,
        }
    } else {
        Color {
            r: 0.06,
            g: 0.09,
            b: 0.16,
            a: 0.12,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::Folder;
    use rune::{ElementInfo, Env, Key, KeyEvent, Mods, Runtime, TitlebarAction};

    /// Docked chrome height: the 42 pt toolbar over the 34 pt filter strip.
    const CHROME_HEIGHT: f32 = TOOLBAR_HEIGHT + FILTER_BAR_HEIGHT;
    const TOOLBAR_LINE: f32 = TOOLBAR_HEIGHT / 2.0;
    const FILTER_LINE: f32 = TOOLBAR_HEIGHT + FILTER_BAR_HEIGHT / 2.0;

    fn header_runtime(state: DesktopState, width: f32) -> Runtime<DesktopState> {
        Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                header_view(s, &PhoenixTheme::for_mode(s.dark), cx)
            },
            (width, CHROME_HEIGHT),
            Env::new(true, 2.0),
        )
    }

    /// A header rendered with no docked right-hand pane at `width`, which leaves the toolbar at
    /// full density.
    fn wide(state: DesktopState) -> Runtime<DesktopState> {
        header_runtime(
            DesktopState {
                inspector_open: false,
                assistant_open: false,
                ..state
            },
            1600.0,
        )
    }

    fn folder(id: u32, parent: Option<u32>, name: &str, item_count: u32) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: parent.map(FolderId),
            name: name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count,
            eagle_extra_json: None,
        }
    }

    /// `Photography › Travel › Kyoto › Night` plus a sibling, opened at `active`.
    fn tree_state(active: Option<u32>) -> DesktopState {
        DesktopState {
            active_view: if active.is_some() {
                ActiveView::SetDetail
            } else {
                ActiveView::AllItems
            },
            active_folder: active.map(FolderId),
            folders: vec![
                folder(1, None, "Photography", 900),
                folder(2, Some(1), "Travel", 300),
                folder(3, Some(2), "Kyoto", 120),
                folder(4, Some(3), "Night", 40),
                folder(5, None, "Architecture", 75),
            ],
            total_items: 975,
            ..DesktopState::default()
        }
    }

    fn element(rt: &Runtime<DesktopState>, key: &str) -> ElementInfo {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .unwrap_or_else(|| panic!("{key} is mounted"))
    }

    fn mounted(rt: &Runtime<DesktopState>, key: &str) -> bool {
        rt.elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some(key) && !e.exiting)
    }

    fn text_of(rt: &Runtime<DesktopState>, key: &str) -> String {
        element(rt, key)
            .text
            .unwrap_or_else(|| panic!("{key} is a text element"))
    }

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("{key} is presented and findable"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
    }

    fn type_text(rt: &mut Runtime<DesktopState>, s: &str) {
        for ch in s.chars() {
            rt.key(KeyEvent {
                key: Key::Text(ch.to_string()),
                mods: Mods::default(),
            });
            rt.frame(0.0);
        }
    }

    fn center_y(rt: &Runtime<DesktopState>, key: &str) -> f32 {
        let [_, y, _, h] = element(rt, key).rect;
        y + h / 2.0
    }

    fn right_edge(rt: &Runtime<DesktopState>, key: &str) -> f32 {
        let [x, _, w, _] = element(rt, key).rect;
        x + w
    }

    #[test]
    fn density_steps_down_with_the_panel_width() {
        assert_eq!(Density::for_width(1200.0), Density::Full);
        assert_eq!(Density::for_width(900.0), Density::Full);
        assert_eq!(Density::for_width(800.0), Density::Medium);
        assert_eq!(Density::for_width(680.0), Density::Compact);
        assert_eq!(Density::for_width(560.0), Density::Tight);
        assert_eq!(Density::for_width(400.0), Density::Micro);
    }

    #[test]
    fn toolbar_is_the_window_drag_band_and_controls_keep_their_presses() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);

        let (x, y) = rt.find("header-spacer").expect("spacer");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        // Linux defers a mouse drag until the pointer crosses the drag threshold.
        if cfg!(all(unix, not(target_os = "macos"))) {
            rt.pointer_move(x + 10.0, y);
        }
        assert_eq!(
            rt.take_titlebar_action(),
            Some(TitlebarAction::Drag),
            "empty toolbar chrome moves the window"
        );
        rt.pointer_up(x, y);
        rt.frame(0.0);

        let (x, y) = rt.find("header-inspector").expect("inspector toggle");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        assert_eq!(rt.take_titlebar_action(), None, "a toggle keeps its press");
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.inspector_open);
    }

    #[test]
    fn toolbar_pads_clear_of_the_window_caption_buttons() {
        let mut rt = wide(tree_state(None));
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = rune::Titlebar::CAPTION_BUTTON_WIDTH * 3.0;
        insets.height = TOOLBAR_HEIGHT;
        rt.set_chrome_insets(insets);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let limit = 1600.0 - insets.trailing;
        let inspector = right_edge(&rt, "header-inspector");
        assert!(
            inspector <= limit - 11.5,
            "the last toggle ends at {inspector}, under the caption buttons from {limit}"
        );

        // With the inspector docked the caption buttons sit over the inspector, not the toolbar.
        let mut rt = header_runtime(tree_state(None), 1600.0);
        rt.set_chrome_insets(insets);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(right_edge(&rt, "header-inspector") > limit);
    }

    #[test]
    fn toolbar_pads_clear_of_the_traffic_lights_past_a_collapsed_sidebar() {
        let state = DesktopState {
            sidebar_collapsed: true,
            ..tree_state(None)
        };
        let mut rt = wide(state);
        let mut insets = rune::ChromeInsets::default();
        insets.leading = 78.0;
        insets.height = TOOLBAR_HEIGHT;
        rt.set_chrome_insets(insets);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let back = element(&rt, "header-back").rect[0];
        assert!(
            back >= 78.0 + 12.0 - 0.5,
            "Back starts at {back}, under the traffic lights"
        );
    }

    #[test]
    fn back_and_forward_walk_the_real_history() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert!(!rt.state.can_navigate_back());
        assert!(!element(&rt, "header-back").focusable);
        assert!(!element(&rt, "header-forward").focusable);

        rt.update(|s, _| {
            s.open_folder_generic(FolderId(2));
            s.open_folder_generic(FolderId(3));
        });
        rt.frame(0.0);
        assert!(element(&rt, "header-back").focusable);

        click(&mut rt, "header-back");
        assert_eq!(rt.state.active_folder, Some(FolderId(2)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        click(&mut rt, "header-back");
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert_eq!(rt.state.active_folder, None);
        assert!(!element(&rt, "header-back").focusable);

        click(&mut rt, "header-forward");
        assert_eq!(rt.state.active_folder, Some(FolderId(2)));
        click(&mut rt, "header-forward");
        assert_eq!(rt.state.active_folder, Some(FolderId(3)));
        assert!(!element(&rt, "header-forward").focusable);
    }

    #[test]
    fn history_steps_restore_the_search_field_text() {
        let mut state = tree_state(None);
        state.search_query = "kyoto".to_string();
        state.search_edit = TextEdit::new("kyoto");
        state.push_nav_history();
        state.search_query.clear();
        state.search_edit = TextEdit::default();

        navigate_back(&mut state);
        assert_eq!(state.search_query, "kyoto");
        assert_eq!(state.search_edit.text, "kyoto");
        navigate_forward(&mut state);
        assert!(state.search_query.is_empty());
        assert!(state.search_edit.text.is_empty());
    }

    #[test]
    fn breadcrumb_shows_the_full_path_and_opens_ancestors() {
        let mut rt = wide(tree_state(Some(3)));
        rt.frame(0.0);
        assert_eq!(text_of(&rt, "header-crumb-root-label"), "All Items");
        assert_eq!(text_of(&rt, "header-crumb-1-label"), "Photography");
        assert_eq!(text_of(&rt, "header-crumb-2-label"), "Travel");
        assert_eq!(text_of(&rt, "header-title"), "Kyoto");
        assert!(
            !mounted(&rt, "header-meta"),
            "the count lives in the status bar"
        );
        assert_eq!(count_readout(&rt.state), "120 items");

        click(&mut rt, "header-crumb-1");
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert_eq!(text_of(&rt, "header-title"), "Photography");
        assert!(rt.state.can_navigate_back());

        click(&mut rt, "header-crumb-root");
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert_eq!(rt.state.active_folder, None);
        assert_eq!(text_of(&rt, "header-title"), "All Items");
        assert_eq!(count_readout(&rt.state), "975 items");
        click(&mut rt, "header-back");
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));
    }

    #[test]
    fn deep_paths_collapse_their_middle() {
        let path = crumbs(&tree_state(Some(4)), 4);
        assert_eq!(
            path,
            vec![
                Crumb::Root("All Items".to_string()),
                Crumb::Folder(FolderId(1), "Photography".to_string()),
                Crumb::Ellipsis(Some(FolderId(2))),
                Crumb::Folder(FolderId(3), "Kyoto".to_string()),
                Crumb::Folder(FolderId(4), "Night".to_string()),
            ]
        );
        assert_eq!(
            crumbs(&tree_state(Some(4)), 2),
            vec![
                Crumb::Ellipsis(Some(FolderId(2))),
                Crumb::Folder(FolderId(3), "Kyoto".to_string()),
                Crumb::Folder(FolderId(4), "Night".to_string()),
            ]
        );
        assert_eq!(
            crumbs(&tree_state(Some(4)), 3),
            vec![
                Crumb::Root("All Items".to_string()),
                Crumb::Ellipsis(Some(FolderId(2))),
                Crumb::Folder(FolderId(3), "Kyoto".to_string()),
                Crumb::Folder(FolderId(4), "Night".to_string()),
            ]
        );
        assert_eq!(
            crumbs(&tree_state(Some(2)), 3).len(),
            3,
            "short paths stay whole"
        );
        assert_eq!(
            crumbs(&tree_state(Some(2)), 1),
            vec![
                Crumb::Ellipsis(Some(FolderId(1))),
                Crumb::Folder(FolderId(2), "Travel".to_string()),
            ]
        );
        assert_eq!(
            crumbs(&tree_state(Some(1)), 1),
            vec![
                Crumb::Ellipsis(None),
                Crumb::Folder(FolderId(1), "Photography".to_string()),
            ],
            "a hidden root opens All Items"
        );

        let mut rt = wide(tree_state(Some(4)));
        rt.frame(0.0);
        click(&mut rt, "header-crumb-more");
        assert_eq!(
            rt.state.active_folder,
            Some(FolderId(2)),
            "… opens the nearest hidden ancestor"
        );
    }

    #[test]
    fn library_views_name_themselves_in_the_breadcrumb() {
        let mut state = tree_state(None);
        assert_eq!(
            crumbs(&state, 4),
            vec![Crumb::Root("All Items".to_string())]
        );
        state.trash_view = true;
        assert_eq!(crumbs(&state, 4), vec![Crumb::Root("Trash".to_string())]);
        state.trash_view = false;
        state.active_view = ActiveView::Duplicates;
        assert_eq!(
            crumbs(&state, 4),
            vec![Crumb::Root("Duplicates".to_string())]
        );
        assert_eq!(count_readout(&state), "0 groups");
    }

    #[test]
    fn clicking_the_sorted_by_readout_opens_the_sort_menu() {
        let mut state = tree_state(None);
        state.filter_bar_open = true;
        let mut rt = wide(state);
        rt.frame(0.0);
        assert!(
            mounted(&rt, "header-sort-readout"),
            "the readout is in the filter bar"
        );
        assert_eq!(rt.state.filter_ui.menu, None);
        click(&mut rt, "header-sort-readout");
        assert_eq!(
            rt.state.filter_ui.menu,
            Some(crate::header_menus::HeaderMenu::View)
        );
        click(&mut rt, "header-sort-readout");
        assert_eq!(rt.state.filter_ui.menu, None, "a second click closes it");
    }

    #[test]
    fn the_view_button_replaces_the_scattered_layout_sort_and_caption_controls() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        for key in [
            "header-layout",
            "header-captions",
            "header-sort",
            "layout-grid",
        ] {
            assert!(!mounted(&rt, key), "{key} now lives in the View popover");
        }
        assert!(mounted(&rt, "header-view"));
        assert_eq!(rt.state.layout_mode, LayoutMode::Justified);
        click(&mut rt, "header-view");
        assert_eq!(
            rt.state.filter_ui.menu,
            Some(crate::header_menus::HeaderMenu::View)
        );
        click(&mut rt, "header-view");
        assert_eq!(rt.state.filter_ui.menu, None);
    }

    #[test]
    fn subfolders_chip_toggles_inside_a_folder() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert!(!mounted(&rt, "filter-chip-subfolders"), "no folder is open");

        let mut rt = wide(tree_state(Some(2)));
        rt.frame(0.0);
        assert!(rt.state.include_subfolders);
        assert_eq!(
            text_of(&rt, "filter-chip-subfolders-label"),
            "Include subfolder items"
        );
        click(&mut rt, "filter-chip-subfolders");
        assert!(!rt.state.include_subfolders);
        assert_eq!(
            text_of(&rt, "filter-chip-subfolders-label"),
            "Include subfolder items"
        );
        assert_eq!(
            element(&rt, "filter-chip-subfolders").label.as_deref(),
            Some("Include subfolder items: Off"),
            "the state is in the accessible label"
        );
        click(&mut rt, "filter-chip-subfolders");
        assert!(rt.state.include_subfolders);
    }

    #[test]
    fn pane_theme_and_filter_strip_toggles_flip_their_state() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        click(&mut rt, "header-inspector");
        assert!(rt.state.inspector_open);
        click(&mut rt, "header-assistant");
        assert!(rt.state.assistant_open);

        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert!(rt.state.dark);
        click(&mut rt, "header-theme");
        assert!(!rt.state.dark);
        assert!(mounted(&rt, "header-zoom"));

        assert!(rt.state.filter_bar_open);
        click(&mut rt, "header-filters");
        assert!(!rt.state.filter_bar_open);
        assert!(!mounted(&rt, "header-filter-bar"));
        click(&mut rt, "header-filters");
        assert!(rt.state.filter_bar_open);
        assert!(
            !mounted(&rt, "header-plugins"),
            "Plugins is in the expanded sidebar"
        );
        rt.update(|s, _| s.sidebar_collapsed = true);
        rt.frame(0.1);
        assert!(mounted(&rt, "header-plugins"), "Suzaku Plugins button");
        // The Plugins button is a runner: it opens a popover, not Settings (the popover itself is
        // mounted by the window root; see `the_plugins_button_runs_plugins_and_manage_reaches_settings`).
        click(&mut rt, "header-plugins");
        assert!(rt.state.runner_popover_open);
        assert!(!rt.state.settings_open);
    }

    #[test]
    fn toolbar_glyphs_are_eighteen_pixels() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        for key in [
            "header-back-glyph",
            "header-inspector-glyph",
            "header-filters-glyph",
        ] {
            let [_, _, w, h] = element(&rt, key).rect;
            assert!(
                (w - 18.0).abs() < 0.5 && (h - 18.0).abs() < 0.5,
                "{key} is {w}x{h}"
            );
        }
    }

    #[test]
    fn the_view_button_opens_and_closes_its_popover_and_closes_the_others() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        rt.update(|s, _| {
            s.filter_popover_open = true;
            s.crumb_popover_open = true;
        });
        click(&mut rt, "header-view");
        assert_eq!(
            rt.state.filter_ui.menu,
            Some(crate::header_menus::HeaderMenu::View)
        );
        assert!(!rt.state.filter_popover_open && !rt.state.crumb_popover_open);
        click(&mut rt, "header-view");
        assert_eq!(rt.state.filter_ui.menu, None);
    }

    #[test]
    fn zoom_steps_the_grid_columns() {
        // `tree_state` has `inspector_open: false`, so the effective default is 5 columns.
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert_eq!(crate::grid::active_columns(&rt.state), 5);
        // `+` means more columns, `−` fewer.
        click(&mut rt, "header-zoom-in");
        assert_eq!(rt.state.grid_columns, 6);
        assert_eq!(crate::grid::active_columns(&rt.state), 6);
        click(&mut rt, "header-zoom-out");
        click(&mut rt, "header-zoom-out");
        assert_eq!(rt.state.grid_columns, 4);
        for _ in 0..10 {
            click(&mut rt, "header-zoom-out");
        }
        assert_eq!(rt.state.grid_columns, MIN_COLUMNS);
        for _ in 0..20 {
            click(&mut rt, "header-zoom-in");
        }
        assert_eq!(rt.state.grid_columns, MAX_COLUMNS);
        assert!((zoom_fraction(MIN_COLUMNS)).abs() < 1e-6);
        assert!((zoom_fraction(MAX_COLUMNS) - 1.0).abs() < 1e-6);
        assert!((zoom_fraction(6) - 0.5).abs() < 1e-6);
        // A pointer press on the rail jumps the thumb under the pointer (the rail's middle).
        click(&mut rt, "header-zoom-rail");
        assert_eq!(rt.state.grid_columns, 6);
    }

    fn badge_runtime(state: DesktopState) -> Runtime<DesktopState> {
        Runtime::new(
            DesktopState {
                inspector_open: false,
                assistant_open: false,
                ..state
            },
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::for_mode(s.dark);
                let mut root = col()
                    .w_full()
                    .h_full()
                    .child(header_view(s, &theme, cx))
                    .child(el().w_full().grow(1.0));
                if let Some(badge) = zoom_badge_view(s, &theme) {
                    root = root.child(badge);
                }
                root
            },
            (1600.0, 600.0),
            Env::new(true, 2.0),
        )
    }

    #[test]
    fn dragging_the_zoom_rail_scrubs_columns_and_shows_the_live_badge() {
        let mut rt = badge_runtime(tree_state(None));
        rt.frame(0.0);
        assert!(!mounted(&rt, "zoom-slider-badge"));
        let [x, y, w, h] = element(&rt, "header-zoom-rail").rect;
        let cy = y + h / 2.0;
        rt.pointer_move(x + 1.0, cy);
        rt.pointer_down(x + 1.0, cy);
        rt.frame(0.0);
        assert_eq!(
            rt.state.grid_columns, MIN_COLUMNS,
            "left end = fewest columns"
        );
        assert!(rt.state.zoom_slider_dragging);
        rt.frame(1.0 / 60.0);
        assert!(
            mounted(&rt, "zoom-slider-badge"),
            "badge shows while dragging"
        );
        assert_eq!(
            text_of(&rt, "zoom-slider-badge-text"),
            format!("{MIN_COLUMNS} cols")
        );
        // Drag across: the count follows the pointer live.
        for step in 1..=10 {
            let px = x + w * step as f32 / 10.0;
            rt.pointer_move(px, cy);
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(
            rt.state.grid_columns, MAX_COLUMNS,
            "right end = most columns"
        );
        assert_eq!(
            text_of(&rt, "zoom-slider-badge-text"),
            format!("{MAX_COLUMNS} cols")
        );
        // The badge sits on the thumb's column, clear of the window's top edge.
        let badge = element(&rt, "zoom-slider-badge").rect;
        let thumb = element(&rt, "header-zoom-thumb").rect;
        assert!(badge[1] >= 0.0, "badge never clips off the top: {badge:?}");
        let (bm, tm) = (badge[0] + badge[2] / 2.0, thumb[0] + thumb[2] / 2.0);
        assert!(
            (bm - tm).abs() < 1.5,
            "badge centred on the thumb: {bm} vs {tm}"
        );
        assert!(
            badge[1] + badge[3] <= thumb[1] || badge[1] >= thumb[1] + thumb[3],
            "badge never covers the thumb: {badge:?} {thumb:?}"
        );
        rt.pointer_up(x + w, cy);
        rt.frame(0.0);
        assert!(!rt.state.zoom_slider_dragging);
        // Released: the badge lingers, then the poll tick hides it.
        assert!(rt.state.zoom_badge_until_s.is_some());
        rt.state.tick_status_toast(50.0);
        assert!(
            rt.state.zoom_badge_until_s.is_some(),
            "the hold starts on the first tick"
        );
        rt.state
            .tick_status_toast(50.0 + crate::state::ZOOM_BADGE_HOLD_S + 0.01);
        assert!(rt.state.zoom_badge_until_s.is_none());
        assert!(zoom_badge_view(&rt.state, &PhoenixTheme::for_mode(true)).is_none());
    }

    #[test]
    fn zoom_step_buttons_pop_the_badge_too() {
        let mut rt = badge_runtime(tree_state(None));
        rt.frame(0.0);
        click(&mut rt, "header-zoom-in");
        assert!(rt.state.zoom_badge_until_s.is_some());
        assert!(mounted(&rt, "zoom-slider-badge"));
        assert_eq!(text_of(&rt, "zoom-slider-badge-text"), "6 cols");
    }

    #[test]
    fn columns_at_maps_the_rail_ends_and_middle() {
        assert_eq!(columns_at(0.0, 38.0), MIN_COLUMNS);
        assert_eq!(columns_at(38.0, 38.0), MAX_COLUMNS);
        assert_eq!(columns_at(19.0, 38.0), 6);
        assert_eq!(columns_at(-5.0, 38.0), MIN_COLUMNS);
        assert_eq!(columns_at(99.0, 38.0), MAX_COLUMNS);
        assert_eq!(columns_at(5.0, 0.0), MIN_COLUMNS);
        // Dragging right never lowers the count.
        let mut prev = columns_at(0.0, 38.0);
        for step in 1..=38 {
            let cols = columns_at(step as f32, 38.0);
            assert!(
                cols >= prev,
                "dragging right adds columns ({prev} -> {cols})"
            );
            prev = cols;
        }
    }

    #[test]
    fn zoom_rail_arrow_keys_move_toward_fewer_and_more_columns() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert_eq!(crate::grid::active_columns(&rt.state), 5);
        // A press on the rail focuses it and jumps to the middle (6 columns).
        click(&mut rt, "header-zoom-rail");
        assert_eq!(rt.state.grid_columns, 6);
        let press = |rt: &mut Runtime<DesktopState>, key: Key| {
            rt.key(KeyEvent {
                key,
                mods: Default::default(),
            });
            rt.frame(0.0);
        };
        press(&mut rt, Key::Right);
        assert_eq!(rt.state.grid_columns, 7, "→ adds a column");
        press(&mut rt, Key::Left);
        press(&mut rt, Key::Left);
        assert_eq!(rt.state.grid_columns, 5, "← removes a column");
    }

    #[test]
    fn zoom_labels_read_as_a_column_count() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert_eq!(
            element(&rt, "header-zoom-out").label.as_deref(),
            Some("Fewer columns")
        );
        assert_eq!(
            element(&rt, "header-zoom-in").label.as_deref(),
            Some("More columns")
        );
        assert_eq!(
            element(&rt, "header-zoom-rail").label.as_deref(),
            Some("Columns: 5")
        );
    }

    #[test]
    fn default_desktop_width_with_inspector_keeps_zoom_slider_and_chip_labels() {
        let state = DesktopState {
            inspector_open: true,
            ..tree_state(Some(2))
        };
        let panel = panel_width(&state, 1440.0);
        assert!(panel >= FULL_PANEL, "panel {panel} clears FULL_PANEL");
        let mut rt = header_runtime(state, 1440.0);
        rt.frame(0.0);
        assert!(mounted(&rt, "header-zoom"), "zoom slider visible at 1440px");
        assert!(
            mounted(&rt, "filter-chip-types-label"),
            "filter chip labels stay readable at 1440px"
        );
    }

    #[test]
    fn inline_search_mirrors_the_query_and_clears() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert!(!mounted(&rt, "header-search-clear"));
        click(&mut rt, "header-search-input");
        type_text(&mut rt, "sun");
        assert_eq!(rt.state.search_query, "sun");
        assert!(mounted(&rt, "header-search-clear"));
        click(&mut rt, "header-search-clear");
        assert!(rt.state.search_query.is_empty());
        assert!(rt.state.search_edit.text.is_empty());
    }

    #[test]
    fn search_input_sits_on_the_fields_centre_line() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        let field = element(&rt, "header-search");
        let input = element(&rt, "header-search-input");
        assert!(
            (center_y(&rt, "header-search-input") - center_y(&rt, "header-search")).abs() < 0.5,
            "input {:?} is centred in field {:?}",
            input.rect,
            field.rect
        );
        assert!(
            (input.rect[3] - (CONTROL_HEIGHT - 2.0)).abs() < 0.5,
            "the input fills the field's inner box, got {}",
            input.rect[3]
        );
        assert!((center_y(&rt, "header-search") - TOOLBAR_LINE).abs() < 0.5);
    }

    #[test]
    fn toolbar_and_filter_controls_share_their_centre_lines() {
        // A leaf keeps Unseen in the filter bar. Collections put it in the strip.
        let mut rt = wide(tree_state(Some(4)));
        rt.frame(0.0);
        for key in [
            "header-back",
            "header-title",
            "header-search",
            "header-view",
            "header-zoom",
            "header-inspector",
            "header-always-on-top",
        ] {
            let y = center_y(&rt, key);
            assert!((y - TOOLBAR_LINE).abs() < 0.75, "{key} centre {y}");
        }
        for key in [
            "filter-chip-color",
            "filter-chip-taglist",
            "filter-chip-folder",
            "filter-chip-shape",
            "filter-chip-rated",
            "filter-chip-types",
            "filter-chip-camera",
            "header-unseen",
            "filter-chip-subfolders",
            "filter-chip-add",
        ] {
            let y = center_y(&rt, key);
            assert!((y - FILTER_LINE).abs() < 0.75, "{key} centre {y}");
        }
    }

    #[test]
    fn filter_chips_open_their_popovers_and_clear_resets_every_filter() {
        use crate::filter_ui::FilterKind;
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert!(!mounted(&rt, "header-filter-reset"));

        for (chip, kind) in [
            ("filter-chip-color", FilterKind::Color),
            ("filter-chip-taglist", FilterKind::Tags),
            ("filter-chip-folder", FilterKind::Folder),
            ("filter-chip-shape", FilterKind::Shape),
            ("filter-chip-rated", FilterKind::Rating),
            ("filter-chip-types", FilterKind::Types),
            ("filter-chip-camera", FilterKind::Camera),
            ("filter-chip-add", FilterKind::Add),
        ] {
            click(&mut rt, chip);
            assert!(rt.state.filter_popover_open, "{chip} opens a popover");
            assert_eq!(rt.state.filter_ui.kind, kind, "{chip}");
            assert_eq!(rt.state.filter_popover_anchor.as_deref(), Some(chip));
            click(&mut rt, chip);
            assert!(!rt.state.filter_popover_open, "{chip} closes it again");
        }

        rt.update(|s, _| {
            s.filter.kinds = vec![MediaKind::Image, MediaKind::Video, MediaKind::AnimatedImage];
            s.filter.min_rating = Some(4);
            s.orientation_filter = Some(OrientationFilter::Landscape);
        });
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        for key in [
            "fa-kind-image",
            "fa-kind-video",
            "fa-kind-gif",
            "fa-rating-min",
            "fa-orientation",
        ] {
            assert!(mounted(&rt, key), "{key} is pinned as a removable chip");
        }
        click(&mut rt, "fa-kind-video");
        assert_eq!(
            rt.state.filter.kinds,
            vec![MediaKind::Image, MediaKind::AnimatedImage]
        );
        click(&mut rt, "fa-orientation");
        assert_eq!(rt.state.orientation_filter, None);
        click(&mut rt, "fa-rating-min");
        assert_eq!(rt.state.filter.min_rating, None);
        click(&mut rt, "header-unseen");
        assert!(rt.state.filter.unseen_only);
        click(&mut rt, "filter-chip-favourites");
        assert!(rt.state.filter.favourite_only);

        click(&mut rt, "header-filter-reset");
        assert!(rt.state.filter.kinds.is_empty());
        assert_eq!(rt.state.orientation_filter, None);
        assert!(!rt.state.filter.unseen_only && !rt.state.filter.favourite_only);
        assert!(!mounted(&rt, "header-filter-reset"));
    }

    #[test]
    fn extra_filters_show_removable_chips_and_count_as_filters() {
        use crate::filters::{Span, TimeFilter, TimePreset};
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        rt.update(|s, _| {
            s.extra.added = TimeFilter::preset(TimePreset::Last7Days, 1_700_000_000_000);
            s.extra.size_bytes = Span {
                min: Some(1_000_000),
                max: None,
            };
            s.extra.has_url = Some(true);
        });
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        for key in ["fa-added", "fa-size", "fa-url-has"] {
            assert!(mounted(&rt, key), "{key} chip");
        }
        assert!(
            mounted(&rt, "header-filter-reset"),
            "extra filters count as filters"
        );
        click(&mut rt, "fa-size");
        assert!(rt.state.extra.size_bytes.is_unbounded());
        click(&mut rt, "header-filter-reset");
        assert!(!rt.state.extra.has_predicates());
    }

    #[test]
    fn color_chip_opens_the_picker_and_shows_the_active_colour() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert!(mounted(&rt, "filter-chip-color-glyph"));
        click(&mut rt, "filter-chip-color");
        assert!(rt.state.filter_popover_open, "opens the colour picker");

        rt.update(|s, _| {
            s.filter_popover_open = false;
            s.active_color_filter = Some(ColorFilterBucket::Blue);
        });
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(mounted(&rt, "filter-chip-color-dot"));
        assert_eq!(
            element(&rt, "filter-chip-color-dot").fill,
            bucket_color(ColorFilterBucket::Blue)
        );
        assert_eq!(
            text_of(&rt, "filter-chip-color-label"),
            ColorFilterBucket::Blue.label()
        );
        assert!(
            mounted(&rt, "header-filter-reset"),
            "a colour counts as a filter"
        );
        // A custom colour shows its own dot and hex.
        rt.update(|s, _| {
            s.active_color_filter = None;
            s.extra.custom_color = Some(crate::filters::CustomColor {
                r: 255,
                g: 128,
                b: 0,
                tolerance: 20,
            });
        });
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(text_of(&rt, "filter-chip-color-label"), "#FF8000");
        click(&mut rt, "filter-chip-color");
        assert!(
            rt.state.filter_popover_open,
            "an active colour still opens the picker"
        );
    }

    #[test]
    fn add_filter_chip_toggles_the_popover() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        click(&mut rt, "filter-chip-add");
        assert!(rt.state.filter_popover_open);
        assert_eq!(rt.state.filter_ui.kind, crate::filter_ui::FilterKind::Add);
        click(&mut rt, "filter-chip-add");
        assert!(!rt.state.filter_popover_open);
    }

    #[test]
    fn active_chips_take_their_category_tint() {
        let state = DesktopState {
            orientation_filter: Some(OrientationFilter::Portrait),
            filter: phoenix_core::Filter {
                kinds: vec![MediaKind::Video],
                min_rating: Some(4),
                ..phoenix_core::Filter::default()
            },
            ..tree_state(None)
        };
        let mut rt = wide(state);
        rt.frame(0.0);
        let theme = PhoenixTheme::for_mode(true);
        // Pinned chips wear their category colour.
        let videos = element(&rt, "fa-kind-video");
        assert_eq!(videos.fill, theme.chip_type.alpha(0.16));
        assert_eq!(videos.border_color, Some(theme.chip_type.alpha(0.50)));
        let portrait = element(&rt, "fa-orientation");
        assert_eq!(portrait.fill, theme.chip_shape.alpha(0.16));
        assert_eq!(portrait.border_color, Some(theme.chip_shape.alpha(0.50)));
        // The buttons of active filters take the tinted capsule, quiet ones stay bare.
        assert_eq!(
            element(&rt, "filter-chip-rated").fill,
            theme.chip_rating.alpha(0.16)
        );
        assert_eq!(element(&rt, "filter-chip-folder").fill, Color::TRANSPARENT);
    }

    #[test]
    fn chrome_docks_a_toolbar_and_filter_strip() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        let theme = PhoenixTheme::for_mode(true);
        let bar = element(&rt, "header-bar");
        assert!(bar.rect[0].abs() < 0.5 && bar.rect[1].abs() < 0.5);
        assert!((bar.rect[3] - CHROME_HEIGHT).abs() < 0.5);

        let toolbar = element(&rt, "header-toolbar");
        assert!((toolbar.rect[3] - TOOLBAR_HEIGHT).abs() < 0.5);
        assert_eq!(toolbar.fill, theme.sidebar);
        let strip = element(&rt, "header-filter-bar");
        assert!((strip.rect[1] - TOOLBAR_HEIGHT).abs() < 0.5);
        assert!((strip.rect[3] - FILTER_BAR_HEIGHT).abs() < 0.5);

        rt.update(|s, _| s.filter_bar_open = false);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(!mounted(&rt, "header-filter-bar"));
    }

    thread_local! {
        /// The window width the narrow-panel test's view estimates its density from.
        static NARROW_WINDOW: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
    }

    #[test]
    fn narrow_panels_drop_controls_but_keep_the_pane_toggles() {
        // 1024 wide with the inspector docked leaves the toolbar 448 pt.
        for (window, inspector, assistant) in [
            (1024.0, true, false),
            (1280.0, true, true),
            (1440.0, true, false),
            (1024.0, false, false),
        ] {
            let state = DesktopState {
                inspector_open: inspector,
                assistant_open: assistant,
                ..tree_state(Some(2))
            };
            let panel = panel_width(&state, window);
            NARROW_WINDOW.with(|w| w.set(window));
            // Render the toolbar at the panel width it would really get, with the density
            // driven by the window width.
            let mut rt = Runtime::new(
                state,
                |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                    let theme = PhoenixTheme::for_mode(s.dark);
                    let insets = toolbar_insets(s, cx.chrome_insets());
                    let window = NARROW_WINDOW.with(std::cell::Cell::get);
                    let usable = panel_width(s, window) - insets.trailing;
                    let density = Density::for_width(usable);
                    toolbar_row(s, &theme, density, usable >= WIDE_PANEL, usable, insets)
                },
                (panel, TOOLBAR_HEIGHT),
                Env::new(true, 2.0),
            );
            rt.frame(0.0);
            let usable = panel;
            // The Assistant toggle gives way only in the Micro toolbar (it has a menu entry).
            assert!(
                mounted(&rt, "header-assistant") || usable < TIGHT_TOOLBAR,
                "the Assistant toggle is kept above the Micro toolbar ({window})"
            );
            for key in ["header-inspector", "header-assistant", "header-back"] {
                if !mounted(&rt, key) {
                    continue;
                }
                let edge = right_edge(&rt, key);
                assert!(
                    edge <= panel + 0.5,
                    "{key} ends at {edge} past the {panel} pt panel ({window}, {inspector}, {assistant})"
                );
            }
        }
    }

    #[test]
    fn the_toolbar_fits_the_minimum_window_with_both_side_panes_open() {
        // The smallest window (960 pt) with the sidebar and the inspector docked leaves the
        // toolbar under 400 pt: every control must sit inside the panel's padding and none may
        // overlap its neighbour.
        for window in [960.0, 1000.0] {
            let state = DesktopState {
                inspector_open: true,
                assistant_open: false,
                ..tree_state(Some(2))
            };
            let panel = panel_width(&state, window);
            NARROW_WINDOW.with(|w| w.set(window));
            let mut rt = Runtime::new(
                state,
                |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                    let theme = PhoenixTheme::for_mode(s.dark);
                    let insets = toolbar_insets(s, cx.chrome_insets());
                    let window = NARROW_WINDOW.with(std::cell::Cell::get);
                    let usable = panel_width(s, window) - insets.trailing;
                    let density = Density::for_width(usable);
                    toolbar_row(s, &theme, density, usable >= WIDE_PANEL, usable, insets)
                },
                (panel, TOOLBAR_HEIGHT),
                Env::new(true, 2.0),
            );
            rt.frame(0.0);
            let edge = right_edge(&rt, "header-inspector");
            assert!(
                edge <= panel - 12.0 + 0.5,
                "the inspector toggle ends at {edge}, past the toolbar padding of the {panel} pt panel ({window})"
            );
            let search = element(&rt, "header-search");
            let search_right = search.rect[0] + search.rect[2];
            let first_control = element(&rt, "header-view").rect[0];
            assert!(
                search_right <= first_control + 0.5,
                "search ({search_right}) overlaps the controls ({first_control}) at {window}"
            );
            let crumb = element(&rt, "header-breadcrumb");
            assert!(
                crumb.rect[0] + crumb.rect[2] <= search.rect[0] + 0.5,
                "the breadcrumb overlaps the search field at {window}"
            );
            if mounted(&rt, "header-crumb-more-label") {
                let more = element(&rt, "header-crumb-more");
                assert!(
                    more.rect[2] >= CRUMB_MORE_W - 0.5,
                    "the … button keeps its width"
                );
            }
        }
    }

    fn minimum_window_toolbar(state: DesktopState, window: f32) -> (Runtime<DesktopState>, f32) {
        let panel = panel_width(&state, window);
        NARROW_WINDOW.with(|w| w.set(window));
        let rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::for_mode(s.dark);
                let insets = toolbar_insets(s, cx.chrome_insets());
                let window = NARROW_WINDOW.with(std::cell::Cell::get);
                let usable = panel_width(s, window) - insets.trailing;
                let density = Density::for_width(usable);
                toolbar_row(s, &theme, density, usable >= WIDE_PANEL, usable, insets)
            },
            (panel, TOOLBAR_HEIGHT),
            Env::new(true, 2.0),
        );
        (rt, panel)
    }

    /// QS4: at the smallest window (960 × 640, sidebar and Info docked) nothing in the toolbar
    /// may be cut by the row's clip or by a neighbour: the title keeps readable room (ending in
    /// an ellipsis when it must), the idle search is a button, and the open field is wide
    /// enough for its placeholder.
    #[test]
    fn nothing_in_the_minimum_window_toolbar_clips_or_overlaps() {
        for window in [960.0, 1000.0] {
            for active in [None, Some(2)] {
                let state = DesktopState {
                    inspector_open: true,
                    ..tree_state(active)
                };
                let (mut rt, panel) = minimum_window_toolbar(state, window);
                rt.frame(0.0);
                let ctx = format!("({window} pt, folder {active:?}, panel {panel})");
                // Every mounted toolbar control lies inside the padded row.
                for e in rt.elements() {
                    let Some(key) = e.key.as_deref() else {
                        continue;
                    };
                    if e.exiting
                        || !key.starts_with("header-")
                        || key.contains("-label")
                        || matches!(key, "header-toolbar" | "header-bar" | "header-right")
                    {
                        continue;
                    }
                    let [x, _, w, _] = e.rect;
                    assert!(
                        x >= 0.0 && x + w <= panel - 12.0 + 0.5,
                        "{key} spans {x}..{} outside the {panel} pt toolbar {ctx}",
                        x + w
                    );
                }
                let search = element(&rt, "header-search");
                assert_eq!(
                    search.rect[2], SEARCH_BUTTON,
                    "an idle search is the icon button {ctx}"
                );
                let title = element(&rt, "header-title");
                assert!(
                    title.rect[2] >= CRUMB_COMPACT_MIN_W - 0.5,
                    "the title keeps {} pt, not {} {ctx}",
                    CRUMB_COMPACT_MIN_W,
                    title.rect[2]
                );
                assert!(
                    title.rect[0] + title.rect[2] <= search.rect[0] + 0.5,
                    "the title runs under the search button {ctx}"
                );
                // Pressing the button opens the field: its input fits the placeholder and the
                // pane toggles stay inside the toolbar.
                click(&mut rt, "header-search");
                assert!(rt.state.search_focused);
                let field = element(&rt, "header-search");
                let input = element(&rt, "header-search-input");
                assert!(
                    input.rect[2] >= 56.0,
                    "placeholder room {} {ctx}",
                    input.rect[2]
                );
                assert!(
                    field.rect[0] + field.rect[2] <= element(&rt, "header-view").rect[0] + 0.5,
                    "the open field overlaps the controls {ctx}"
                );
                assert!(
                    right_edge(&rt, "header-inspector") <= panel - 12.0 + 0.5,
                    "the Info toggle left the toolbar {ctx}"
                );
                for e in rt.elements() {
                    let Some(key) = e.key.as_deref() else {
                        continue;
                    };
                    if e.exiting
                        || !key.starts_with("header-")
                        || key.contains("-label")
                        || matches!(key, "header-toolbar" | "header-bar" | "header-right")
                    {
                        continue;
                    }
                    let [x, _, w, _] = e.rect;
                    assert!(
                        x + w <= panel - 12.0 + 0.5,
                        "{key} clipped while searching {ctx}"
                    );
                }
            }
        }
    }

    /// A query that is applied but not being typed in keeps the breadcrumb in the Micro toolbar
    /// (the search stays a button, marked active); only the focused field takes its room.
    #[test]
    fn an_applied_query_keeps_the_breadcrumb_in_the_micro_toolbar() {
        let mut state = DesktopState {
            inspector_open: true,
            ..tree_state(Some(2))
        };
        state.search_query = "kyoto".to_string();
        let (mut rt, _) = minimum_window_toolbar(state, 960.0);
        rt.frame(0.0);
        let search = element(&rt, "header-search");
        assert_eq!(search.rect[2], SEARCH_BUTTON, "still the collapsed button");
        assert!(
            search.label.as_deref().is_some_and(|l| l.contains("kyoto")),
            "the button says what is searched: {:?}",
            search.label
        );
        let crumb = element(&rt, "header-breadcrumb");
        assert!(crumb.rect[2] > 0.0, "the breadcrumb is still there");
        assert!(crumb.rect[0] + crumb.rect[2] <= search.rect[0] + 0.5);
        click(&mut rt, "header-search");
        assert!(rt.state.search_focused);
        assert!(
            !rt.elements()
                .iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some("header-breadcrumb")),
            "the focused field takes the breadcrumb's room"
        );
    }

    /// Below `SEARCH_SCOPE_MIN_WIDTH` the scope dropdown used to disappear altogether.
    #[test]
    fn the_search_scope_stays_reachable_in_a_narrow_field() {
        let state = DesktopState::default();
        assert!(Density::Micro.search_width(300.0, true) < SEARCH_SCOPE_MIN_WIDTH);
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, _cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::for_mode(s.dark);
                search_field(s, &theme, Density::Micro, false, 300.0)
            },
            (400.0, 60.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("header-search-scope")),
            "the scope button is in the narrow field"
        );
        click(&mut rt, "header-search-scope");
        assert_eq!(
            rt.state.filter_ui.menu,
            Some(crate::header_menus::HeaderMenu::Scope)
        );
    }

    #[test]
    fn long_folder_titles_truncate_and_keep_controls_visible() {
        let mut state = tree_state(Some(3));
        state.folders[2].name = "an extremely long folder name that never fits ".repeat(4);
        let mut rt = header_runtime(state, 1100.0);
        rt.frame(0.0);
        assert!(right_edge(&rt, "header-inspector") <= 1100.0 + 0.5);
        let title = element(&rt, "header-title");
        assert!(title.rect[2] <= CRUMB_MAX_W * 1.5 + 0.5);
    }

    #[test]
    fn breadcrumb_never_overlaps_search_at_1440_with_side_panes_open() {
        for (inspector, assistant) in [(true, false), (false, true), (true, true)] {
            let mut state = tree_state(Some(2));
            state.folders[1].name = "Kyoto 2026 Autumn Reference Set".to_string();
            state.inspector_open = inspector;
            state.assistant_open = assistant;
            let panel = panel_width(&state, 1440.0);
            NARROW_WINDOW.with(|w| w.set(1440.0));
            let mut rt = Runtime::new(
                state,
                |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                    let theme = PhoenixTheme::for_mode(s.dark);
                    let insets = toolbar_insets(s, cx.chrome_insets());
                    let window = NARROW_WINDOW.with(std::cell::Cell::get);
                    let usable = panel_width(s, window) - insets.trailing;
                    let density = Density::for_width(usable);
                    toolbar_row(s, &theme, density, usable >= WIDE_PANEL, usable, insets)
                },
                (panel, TOOLBAR_HEIGHT),
                Env::new(true, 2.0),
            );
            rt.frame(0.0);
            let crumb = element(&rt, "header-breadcrumb");
            let search = element(&rt, "header-search");
            let crumb_right = crumb.rect[0] + crumb.rect[2];
            assert!(
                crumb_right <= search.rect[0] + 0.5,
                "breadcrumb right ({crumb_right}) overlaps search left ({}) at 1440px (inspector={inspector}, assistant={assistant})",
                search.rect[0]
            );
            assert!(
                right_edge(&rt, "header-inspector") <= panel + 0.5,
                "header-inspector overflows panel {panel} (inspector={inspector}, assistant={assistant})"
            );
        }
    }

    #[test]
    fn the_count_marks_a_partial_first_page_until_the_full_snapshot_lands() {
        let mut state = DesktopState {
            active_view: ActiveView::AllItems,
            ..DesktopState::default()
        };
        let rows = (1..=512)
            .map(|id| phoenix_protocol::ItemSummary {
                id: phoenix_core::ItemId(id),
                name: format!("item {id}"),
                ext: "png".into(),
                kind: phoenix_core::MediaKind::Image,
                size_bytes: 1,
                width: 1,
                height: 1,
                duration_ms: None,
                created_at_ms: 0,
                rating: 0,
                content_rating: phoenix_core::ContentRating::Unrated,
                favourite: false,
                seen: false,
                folders: Vec::new(),
                thumbhash: None,
                palettes: Vec::new(),
            })
            .collect();
        state
            .store
            .install_first_page(rows, std::collections::HashMap::new(), false);
        assert_eq!(count_readout(&state), "512+ items…");

        state.store.install_snapshot(
            std::sync::Arc::new(crate::item_store::QuerySnapshot::new(
                (1..=1_507).collect(),
                Vec::new(),
            )),
            true,
            0,
        );
        assert_eq!(count_readout(&state), "1,507 items");
    }

    // ── Search, crumbs, counts, ribbon & plugin actions ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn a_focused_search_field_expands_when_the_toolbar_has_room() {
        for density in [
            Density::Micro,
            Density::Tight,
            Density::Compact,
            Density::Medium,
        ] {
            let usable = 600.0;
            let focused = density.search_width(usable, true);
            assert!(
                (SEARCH_FOCUSED_MIN_WIDTH..=SEARCH_FOCUSED_MAX_WIDTH).contains(&focused),
                "{density:?} focused width {focused}"
            );
            assert!(focused >= density.search_width(usable, false));
        }
        assert!(Density::Full.search_width(2400.0, true) <= SEARCH_FOCUSED_MAX_WIDTH);
        // Below 560 pt usable the toolbar cannot give the room: unchanged.
        assert_eq!(
            Density::Micro.search_width(500.0, true),
            Density::Micro.search_width_unfocused(500.0, true)
        );
    }

    #[test]
    fn breadcrumbs_step_down_through_two_segments() {
        let d = Density::Full;
        assert_eq!(d.max_crumbs(1400.0), 5);
        assert_eq!(d.max_crumbs(1200.0), 4);
        assert_eq!(d.max_crumbs(1100.0), 3);
        assert_eq!(d.max_crumbs(1000.0), 2);
        assert_eq!(d.max_crumbs(960.0), 2);
        assert_eq!(d.max_crumbs(860.0), 1);
        assert_eq!(d.max_crumbs(700.0), 1);
    }

    #[test]
    fn the_folder_grid_count_reports_its_sets_and_items() {
        let mut state = tree_state(Some(1));
        state.active_view = ActiveView::SetsGrid;
        assert_eq!(count_readout(&state), "1 set · 900 items");
        state.folder_meta.insert(
            FolderId(1),
            crate::state::FolderDisplayMeta {
                set_count: 4,
                ..crate::state::FolderDisplayMeta::default()
            },
        );
        assert_eq!(count_readout(&state), "4 sets · 900 items");
        state.active_folder = None;
        assert_eq!(count_readout(&state), "2 sets · 975 items");
    }

    #[test]
    fn the_filter_ribbon_pins_clear_outside_its_scroll_and_shows_smart_views() {
        let mut state = tree_state(None);
        state.filter_bar_open = false;
        state.untagged_only = true;
        state.unsorted_only = true;
        state.filter.extensions = (0..30).map(|i| format!("ext{i}")).collect();
        let mut rt = wide(state);
        rt.frame(0.0);
        assert!(mounted(&rt, "header-active-filters-ribbon"));
        assert!(mounted(&rt, "filter-active-untagged"));
        assert!(mounted(&rt, "filter-active-unsorted"));
        let scroll = element(&rt, "header-active-filters-scroll");
        let clear = element(&rt, "header-filter-reset");
        assert!(
            !clear.path.starts_with(&format!("{}/", scroll.path)),
            "Clear is not inside the scrolling chips"
        );
        let ribbon = element(&rt, "header-active-filters-ribbon");
        let clear_right = clear.rect[0] + clear.rect[2];
        let ribbon_right = ribbon.rect[0] + ribbon.rect[2];
        assert!(
            clear_right <= ribbon_right + 0.5 && clear_right >= ribbon_right - 12.0,
            "Clear sits on the trailing edge: {clear_right} vs {ribbon_right}"
        );
    }

    #[test]
    fn the_actions_button_opens_and_closes_the_panel_on_a_wide_toolbar() {
        let mut rt = wide(tree_state(None));
        rt.frame(0.0);
        assert!(mounted(&rt, "header-actions"));
        click(&mut rt, "header-actions");
        assert!(rt.state.actions.open);
        click(&mut rt, "header-actions");
        assert!(!rt.state.actions.open);
        // A narrow toolbar keeps its room for the pane toggles.
        let mut rt = header_runtime(tree_state(None), 900.0);
        rt.frame(0.0);
        assert!(!mounted(&rt, "header-actions"));
    }

    #[test]
    fn plugin_toolbar_actions_get_a_compact_menu_button() {
        let mut state = tree_state(None);
        assert!(
            toolbar_plugin_actions(&state).is_empty(),
            "zero bundled plugins means no toolbar actions until installed"
        );
        let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut state,
            &["batch-curation-macros"],
        );
        assert!(
            !toolbar_plugin_actions(&state).is_empty(),
            "an installed and enabled batch macros plugin contributes toolbar actions"
        );
        let mut rt = wide(state);
        rt.frame(0.0);
        assert!(mounted(&rt, "header-plugin-actions"));
        click(&mut rt, "header-plugin-actions");
        assert!(rt.state.plugin_toolbar_menu_open);
        // A narrow toolbar never grows the extra button.
        let mut narrow_state = tree_state(None);
        narrow_state
            .prefs
            .enabled_plugins
            .push("batch-curation-macros".to_string());
        let mut rt = header_runtime(narrow_state, 900.0);
        rt.frame(0.0);
        assert!(
            mounted(&rt, "header-inspector"),
            "the narrow toolbar rendered"
        );
        assert!(!mounted(&rt, "header-plugin-actions"));
    }

    #[test]
    fn a_focused_search_never_pushes_the_pane_toggles_out_or_overlaps_crumbs() {
        for usable_target in [560.0_f32, 640.0, 720.0, 800.0, 900.0, 960.0] {
            for focused in [false, true] {
                let state = DesktopState {
                    search_focused: focused,
                    inspector_open: true,
                    assistant_open: false,
                    ..tree_state(Some(4))
                };
                // The window that leaves `usable_target` for the toolbar beside sidebar + Info.
                let window = usable_target + (1600.0 - panel_width(&state, 1600.0));
                let panel = panel_width(&state, window);
                NARROW_WINDOW.with(|w| w.set(window));
                let mut rt = Runtime::new(
                    state,
                    |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                        let theme = PhoenixTheme::for_mode(s.dark);
                        let insets = toolbar_insets(s, cx.chrome_insets());
                        let window = NARROW_WINDOW.with(std::cell::Cell::get);
                        let usable = panel_width(s, window) - insets.trailing;
                        let density = Density::for_width(usable);
                        toolbar_row(s, &theme, density, usable >= WIDE_PANEL, usable, insets)
                    },
                    (panel, TOOLBAR_HEIGHT),
                    Env::new(true, 2.0),
                );
                rt.frame(0.0);
                for key in ["header-inspector", "header-assistant"] {
                    let edge = right_edge(&rt, key);
                    assert!(
                        edge <= panel + 0.5,
                        "{key} ends at {edge} past {panel} (usable {usable_target}, focused {focused})"
                    );
                }
                let search = element(&rt, "header-search").rect;
                if focused && usable_target >= SEARCH_FOCUS_MIN_USABLE {
                    assert!(
                        search[2] >= SEARCH_FOCUSED_MIN_WIDTH - 0.5,
                        "focused search is roomy at {usable_target}: {search:?}"
                    );
                }
                if mounted(&rt, "header-breadcrumb") {
                    let crumbs = element(&rt, "header-breadcrumb").rect;
                    assert!(
                        crumbs[0] + crumbs[2] <= search[0] + 0.5
                            || search[0] + search[2] <= crumbs[0] + 0.5,
                        "breadcrumb {crumbs:?} overlaps search {search:?} at {usable_target}"
                    );
                }
            }
        }
    }

    // ── Calm filter strip, active layout mode ───────────────────────────────────────────

    /// Lets colour transitions land.
    fn settle(rt: &mut Runtime<DesktopState>) {
        for _ in 0..4 {
            rt.frame(1.0);
        }
    }

    fn inside(outer: [f32; 4], inner: [f32; 4]) -> bool {
        inner[0] >= outer[0] - 0.5
            && inner[0] + inner[2] <= outer[0] + outer[2] + 0.5
            && inner[1] >= outer[1] - 0.5
            && inner[1] + inner[3] <= outer[1] + outer[3] + 0.5
    }

    #[test]
    fn filter_strip_groups_its_buttons_without_clipping() {
        // A leaf keeps Unseen in the filter bar. Collections put it in the strip.
        for (width, inspector) in [
            (1280.0, false),
            (1280.0, true),
            (1440.0, false),
            (1440.0, true),
        ] {
            let mut rt = header_runtime(
                DesktopState {
                    inspector_open: inspector,
                    assistant_open: false,
                    ..tree_state(Some(4))
                },
                width,
            );
            rt.frame(0.0);
            let ctx = format!("{width} pt, inspector {inspector}");
            // Order: Color · Tags · Folder | Shape · Rating · Types | Unseen · Favourites.
            let x = |key: &str| element(&rt, key).rect[0];
            assert!(x("filter-chip-color") < x("filter-chip-taglist"));
            assert!(x("filter-chip-taglist") < x("filter-chip-folder"));
            assert!(x("filter-chip-folder") < x("filter-group-divider-0"));
            assert!(x("filter-group-divider-0") < x("filter-chip-shape"));
            assert!(x("filter-chip-shape") < x("filter-chip-rated"));
            assert!(x("filter-chip-rated") < x("filter-chip-types"));
            assert!(x("filter-chip-types") < x("filter-group-divider-1"));
            if mounted(&rt, "filter-chip-camera") {
                assert!(x("filter-chip-types") < x("filter-chip-camera"));
                assert!(x("filter-chip-camera") < x("filter-group-divider-1"));
            }
            assert!(x("filter-group-divider-1") < x("header-unseen"));
            // Nothing in the scrolling strip runs past its right edge.
            let strip = element(&rt, "header-filter-scroll").rect;
            let last = if mounted(&rt, "filter-chip-favourites") {
                "filter-chip-favourites"
            } else {
                "header-unseen"
            };
            assert!(
                inside(strip, element(&rt, last).rect),
                "{last} is not clipped ({ctx})"
            );
            assert!(inside(strip, element(&rt, "filter-chip-color").rect));
            // The scope switch sits apart, right of the strip, before `+`.
            let scope = element(&rt, "filter-chip-subfolders").rect;
            assert!(
                scope[0] >= strip[0] + strip[2] - 0.5,
                "subfolders is outside the filters ({ctx})"
            );
            assert!(scope[0] < x("filter-chip-add"));
            assert!(
                element(&rt, "filter-chip-subfolders-label")
                    .text_size
                    .is_some()
            );
        }
    }

    #[test]
    fn the_filter_strip_never_half_clips_a_button_and_labels_go_together() {
        // A leaf keeps Unseen in the filter bar. Collections put it in the strip.
        let buttons = [
            ("filter-chip-color", "filter-chip-color-label"),
            ("filter-chip-taglist", "filter-chip-taglist-label"),
            ("filter-chip-folder", "filter-chip-folder-label"),
            ("filter-chip-shape", "filter-chip-shape-label"),
            ("filter-chip-rated", "filter-chip-rated-label"),
            ("filter-chip-types", "filter-chip-types-label"),
            ("filter-chip-camera", "filter-chip-camera-label"),
            ("header-unseen", "header-unseen-label"),
            ("filter-chip-favourites", "filter-chip-favourites-label"),
        ];
        for (width, inspector, active) in [
            (960.0, true, false),
            (960.0, true, true),
            (1100.0, true, true),
            (1280.0, true, false),
            (1280.0, false, true),
            (1440.0, false, false),
            (1700.0, false, true),
        ] {
            let mut state = DesktopState {
                inspector_open: inspector,
                assistant_open: false,
                ..tree_state(Some(4))
            };
            if active {
                state.filter.min_rating = Some(4);
                state.filter.kinds.push(MediaKind::Video);
                state.filter.unseen_only = true;
            }
            let mut rt = header_runtime(state, width);
            rt.frame(0.0);
            let ctx = format!("{width} pt, inspector {inspector}, active {active}");
            let strip = element(&rt, "header-filter-scroll").rect;
            // The Camera button only joins a strip with room for it.
            let camera = mounted(&rt, "filter-chip-camera");
            assert!(camera || inspector, "a wide strip offers Camera ({ctx})");
            assert!(!camera || width > 1100.0, "no room for Camera ({ctx})");
            let buttons: Vec<_> = buttons
                .into_iter()
                .filter(|(key, _)| camera || *key != "filter-chip-camera")
                .collect();
            let labelled = buttons
                .iter()
                .filter(|(_, label)| mounted(&rt, label))
                .count();
            assert!(
                labelled == 0 || labelled == buttons.len(),
                "{labelled} of {} buttons keep their label — all or none ({ctx})",
                buttons.len()
            );
            for (key, _) in buttons {
                assert!(mounted(&rt, key), "{key} is on the strip ({ctx})");
                let rect = element(&rt, key).rect;
                assert!(
                    inside(strip, rect),
                    "{key} {rect:?} is clipped by the strip {strip:?} ({ctx})"
                );
            }
            // `+ Add` is never pushed off the bar.
            let bar = element(&rt, "header-filter-bar").rect;
            assert!(inside(bar, element(&rt, "filter-chip-add").rect), "{ctx}");
        }
    }

    #[test]
    fn the_zoom_knob_stays_visible_on_the_light_toolbar() {
        for dark in [false, true] {
            let mut rt = wide(DesktopState {
                dark,
                ..tree_state(None)
            });
            settle(&mut rt);
            let theme = PhoenixTheme::for_mode(dark);
            let knob = element(&rt, "header-zoom-thumb");
            let rim = knob.border_color.expect("the knob has a rim");
            // The rim must separate the knob from the toolbar behind it, not just from itself.
            let behind = theme.sidebar;
            let lum = |c: Color| 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
            let over = |c: Color, bg: Color| lum(bg) * (1.0 - c.a) + lum(c) * c.a;
            let contrast = (over(rim, behind) - lum(behind)).abs();
            assert!(
                contrast >= if dark { 0.04 } else { 0.25 },
                "dark={dark}: the knob rim reads against the toolbar (contrast {contrast})"
            );
            if !dark {
                assert!(rim.a >= 0.5, "light rim is not a faint hairline: {rim:?}");
            }
        }
    }

    #[test]
    fn ghost_toggles_are_borderless_until_active() {
        let mut rt = wide(tree_state(None));
        settle(&mut rt);
        let theme = PhoenixTheme::for_mode(rt.state.dark);
        for key in [
            "filter-chip-color",
            "filter-chip-taglist",
            "filter-chip-folder",
            "filter-chip-shape",
            "filter-chip-rated",
            "filter-chip-types",
            "filter-chip-camera",
            "header-unseen",
            "filter-chip-favourites",
        ] {
            let chip = element(&rt, key);
            assert_eq!(
                chip.fill,
                Color::TRANSPARENT,
                "{key} rests without a capsule"
            );
            assert!(
                chip.border_color.is_none_or(|c| c.a == 0.0),
                "{key} rests without a border"
            );
        }
        rt.update(|s, _| s.filter.min_rating = Some(4));
        settle(&mut rt);
        let rated = element(&rt, "filter-chip-rated");
        assert_eq!(
            rated.fill,
            theme.chip_rating.alpha(0.16),
            "active ghost gets its tinted capsule"
        );
        assert_eq!(rated.border_color, Some(theme.chip_rating.alpha(0.50)));
    }

    #[test]
    fn the_view_button_shows_the_active_layout_glyph() {
        for mode in [
            LayoutMode::Grid,
            LayoutMode::List,
            LayoutMode::Justified,
            LayoutMode::Masonry,
        ] {
            let mut rt = wide(DesktopState {
                layout_mode: mode,
                ..tree_state(None)
            });
            rt.frame(0.0);
            assert!(mounted(&rt, "header-view-glyph") || mounted(&rt, "header-view"));
            assert_eq!(rt.state.layout_mode, mode);
        }
    }

    #[test]
    fn in_view_lock_folder_button_shows_for_unlocked_vault_and_subfolder_and_fits_1280_and_1440() {
        let make_state = |active_id: u32, inspector: bool, unlock_vault: bool| {
            let mut state = DesktopState {
                active_view: ActiveView::SetDetail,
                active_folder: Some(FolderId(active_id)),
                inspector_open: inspector,
                folders: vec![
                    phoenix_core::Folder {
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
                        item_count: 4,
                        eagle_extra_json: None,
                    },
                    phoenix_core::Folder {
                        id: FolderId(2),
                        eagle_id: None,
                        parent_id: None,
                        name: "Private Vault".into(),
                        description: None,
                        tags: Vec::new(),
                        modified_at_ms: 0,
                        sort_order: 1,
                        cover_item_id: None,
                        pinned: false,
                        unseen_count: 0,
                        item_count: 5,
                        eagle_extra_json: Some(r#"{"password":"vault-pw"}"#.into()),
                    },
                    phoenix_core::Folder {
                        id: FolderId(3),
                        eagle_id: None,
                        parent_id: Some(FolderId(2)),
                        name: "Vault Subfolder".into(),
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
                    phoenix_core::Folder {
                        id: FolderId(4),
                        eagle_id: None,
                        parent_id: Some(FolderId(3)),
                        name: "Nested Vault".into(),
                        description: None,
                        tags: Vec::new(),
                        modified_at_ms: 0,
                        sort_order: 0,
                        cover_item_id: None,
                        pinned: false,
                        unseen_count: 0,
                        item_count: 2,
                        eagle_extra_json: Some(r#"{"password":"inner-pw"}"#.into()),
                    },
                ],
                ..DesktopState::default()
            };
            state.touch_folder_tree();
            if unlock_vault {
                assert!(state.try_unlock_folder(FolderId(2), "vault-pw"));
            }
            state
        };

        // 1. Public folder and still-locked vault do NOT show the Lock Folder button.
        for (fid, unlocked) in [(1, true), (2, false), (3, false), (4, true)] {
            let state = make_state(fid, true, unlocked);
            let panel = panel_width(&state, 1440.0);
            let mut rt = header_runtime(state, panel);
            rt.frame(0.0);
            assert!(
                !mounted(&rt, "header-lock-folder"),
                "Lock Folder button must not show for folder {fid} (unlocked={unlocked})"
            );
        }

        // 2. Both directly protected unlocked folder (2) and unlocked plain subfolder (3) show
        //    the labeled Lock Folder button cleanly inside 1280x720 and 1440x900 bounds.
        for window in [1280.0_f32, 1440.0] {
            for inspector in [false, true] {
                for active_fid in [2_u32, 3] {
                    let state = make_state(active_fid, inspector, true);
                    let panel = panel_width(&state, window);
                    NARROW_WINDOW.with(|w| w.set(window));
                    let mut rt = Runtime::new(
                        state,
                        |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                            let theme = PhoenixTheme::for_mode(s.dark);
                            let insets = toolbar_insets(s, cx.chrome_insets());
                            let window = NARROW_WINDOW.with(std::cell::Cell::get);
                            let usable = panel_width(s, window) - insets.trailing;
                            let density = Density::for_width(usable);
                            toolbar_row(s, &theme, density, usable >= WIDE_PANEL, usable, insets)
                        },
                        (panel, TOOLBAR_HEIGHT),
                        Env::new(true, 2.0),
                    );
                    rt.frame(0.0);

                    let ctx =
                        format!("window={window}, inspector={inspector}, folder={active_fid}");
                    assert!(
                        mounted(&rt, "header-lock-folder"),
                        "Lock Folder button must mount ({ctx})"
                    );
                    assert!(
                        mounted(&rt, "header-lock-folder-label"),
                        "Lock Folder text label must be visible at {window} ({ctx})"
                    );
                    let btn = element(&rt, "header-lock-folder");
                    let crumb = element(&rt, "header-breadcrumb");
                    let search = element(&rt, "header-search");
                    assert!(
                        crumb.rect[0] + crumb.rect[2] <= btn.rect[0] + 0.5,
                        "breadcrumb overlaps Lock Folder button ({ctx})"
                    );
                    assert!(
                        btn.rect[0] + btn.rect[2] <= search.rect[0] + 0.5,
                        "Lock Folder button overlaps search ({ctx})"
                    );
                    assert!(
                        right_edge(&rt, "header-inspector") <= panel - 12.0 + 0.5,
                        "header-inspector overflows {panel} pt toolbar ({ctx})"
                    );
                }
            }
        }

        // 3. Clicking the in-view Lock Folder button from subfolder (3) triggers chain relock
        //    (re-locking ancestor 2 AND unlocked nested child vault 4) and hides the button.
        let mut state = make_state(3, false, true);
        assert!(state.try_unlock_folder(FolderId(4), "inner-pw"));
        let panel = panel_width(&state, 1280.0);
        let mut rt = header_runtime(state, panel);
        rt.frame(0.0);
        assert!(mounted(&rt, "header-lock-folder"));
        click(&mut rt, "header-lock-folder");
        rt.frame(0.0);
        assert!(rt.state.is_folder_locked(FolderId(2)));
        assert!(rt.state.is_folder_locked(FolderId(3)));
        assert!(rt.state.is_folder_locked(FolderId(4)));
        assert!(!mounted(&rt, "header-lock-folder"));
    }

    thread_local! {
        static PANEL_TOOLBAR_CFG: std::cell::Cell<(f32, bool)> =
            const { std::cell::Cell::new((0.0, false)) };
    }

    fn panel_toolbar_runtime(
        state: DesktopState,
        panel: f32,
        compact_title: bool,
    ) -> Runtime<DesktopState> {
        PANEL_TOOLBAR_CFG.with(|c| c.set((panel, compact_title)));
        Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let (panel, compact_title) = PANEL_TOOLBAR_CFG.with(std::cell::Cell::get);
                let theme = PhoenixTheme::for_mode(s.dark);
                let mut insets = toolbar_insets(s, cx.chrome_insets());
                insets.compact_title = compact_title;
                if !s.sidebar_collapsed {
                    insets.right_width = cx.layout_size("header-right").map(|size| size[0]);
                }
                let extra = if s.sidebar_collapsed {
                    COLLAPSED_SIDEBAR_EXTRA
                } else {
                    0.0
                };
                let usable = panel - insets.leading - insets.trailing - extra;
                let density = Density::for_width(usable);
                toolbar_row(s, &theme, density, usable >= WIDE_PANEL, usable, insets)
            },
            (panel, TOOLBAR_HEIGHT),
            Env::new(true, 2.0),
        )
    }

    fn sibling_folder_state() -> DesktopState {
        let mut state = tree_state(Some(1));
        state.folders[0].name = "karen".to_string();
        state.touch_folder_tree();
        assert!(
            state.sibling_navigation(FolderId(1)).is_some(),
            "test folder must have a sibling for < > controls"
        );
        state
    }

    /// Regression test: at narrow and Tight widths (with or without sibling `< >` navigation),
    /// margins tighten and unfocused search collapses to its 30×30 icon button earlier so
    /// `header-back` and `header-forward` stay visible and unclipped, and clicking the collapsed
    /// search button still expands & focuses `header-search-input` cleanly.
    #[test]
    fn narrow_and_tight_toolbars_collapse_search_earlier_to_keep_history_arrows_visible() {
        for panel in [420.0_f32, 480.0, 520.0, 540.0, 560.0, 600.0] {
            for compact_title in [false, true] {
                let mut rt = panel_toolbar_runtime(sibling_folder_state(), panel, compact_title);
                rt.frame(0.0);
                rt.frame(1.0 / 60.0);
                let ctx = format!("panel={panel}, sibling_nav={compact_title}");
                assert!(
                    mounted(&rt, "header-back") && mounted(&rt, "header-forward"),
                    "Back/Forward history arrows must stay mounted ({ctx})"
                );
                if compact_title {
                    assert!(
                        mounted(&rt, "creator-nav"),
                        "sibling nav < > stays mounted ({ctx})"
                    );
                }
                assert!(
                    right_edge(&rt, "header-inspector") <= panel + 0.5,
                    "right controls must not clip ({ctx})"
                );
                let nav = element(&rt, "header-nav").rect;
                let crumb = element(&rt, "header-breadcrumb").rect;
                let search = element(&rt, "header-search").rect;
                let right = element(&rt, "header-right").rect;
                assert!(
                    nav[0] + nav[2] <= crumb[0] + 0.5,
                    "nav overlaps breadcrumb ({ctx})"
                );
                assert!(
                    crumb[0] + crumb[2] <= search[0] + 0.5,
                    "breadcrumb overlaps search ({ctx})"
                );
                assert!(
                    search[0] + search[2] <= right[0] + 0.5,
                    "search overlaps right controls ({ctx})"
                );
            }
        }

        // At Tight width (520 pt) with sibling nav < >, search collapses early to the 30×30 icon
        // button so Back/Forward remain visible; clicking the button expands and focuses search.
        for panel in [420.0_f32, 520.0] {
            let mut rt = panel_toolbar_runtime(sibling_folder_state(), panel, true);
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
            let ctx = format!("panel={panel}");
            assert_eq!(
                element(&rt, "header-search").rect[2],
                SEARCH_BUTTON,
                "unfocused search collapses to icon button earlier ({ctx})"
            );
            assert!(
                mounted(&rt, "header-back") && mounted(&rt, "header-forward"),
                "history arrows stay visible beside collapsed search ({ctx})"
            );

            click(&mut rt, "header-search");
            assert!(
                rt.state.search_focused,
                "clicking collapsed search focuses search ({ctx})"
            );
            assert!(
                mounted(&rt, "header-search-input"),
                "clicking collapsed search mounts header-search-input ({ctx})"
            );
            let input = element(&rt, "header-search-input").rect;
            assert!(
                input[2] >= 56.0,
                "expanded search input keeps readable width ({ctx}): {input:?}"
            );
            let search = element(&rt, "header-search").rect;
            let right = element(&rt, "header-right").rect;
            assert!(
                search[0] + search[2] <= right[0] + 0.5,
                "expanded search overlaps right controls ({ctx})"
            );
            assert!(
                right_edge(&rt, "header-inspector") <= panel + 0.5,
                "right controls clipped when search expanded ({ctx})"
            );
        }
    }

    /// Exhaustive sweep across toolbar widths (420..=1440 px), sibling nav on/off, collapsed
    /// sidebar on/off, open pane combinations, and focused/unfocused search verifying zero
    /// overlap and zero right-edge clipping.
    #[test]
    fn toolbar_never_overlaps_or_clips_across_all_widths_and_configurations() {
        let widths = [
            420.0_f32, 480.0, 520.0, 560.0, 600.0, 640.0, 740.0, 840.0, 1080.0, 1440.0,
        ];
        let pane_combos = [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
        ];

        for panel in widths {
            for compact_title in [false, true] {
                for sidebar_collapsed in [false, true] {
                    for (inspector, viewer_pane, assistant) in pane_combos {
                        for search_focused in [false, true] {
                            let mut state = sibling_folder_state();
                            state.sidebar_collapsed = sidebar_collapsed;
                            state.inspector_open = inspector;
                            state.viewer_pane_open = viewer_pane;
                            state.assistant_open = assistant;
                            state.search_focused = search_focused;

                            let mut rt = panel_toolbar_runtime(state, panel, compact_title);
                            for frame in 0..2 {
                                rt.frame(f64::from(frame) / 60.0);
                                let ctx = format!(
                                    "panel={panel}, sibling={compact_title}, collapsed={sidebar_collapsed}, panes=({inspector},{viewer_pane},{assistant}), focused={search_focused}, frame={frame}"
                                );
                                let mut prev_end = 0.0_f32;
                                for key in [
                                    "header-app-menu",
                                    "sidebar-collapse",
                                    "header-nav",
                                    "header-breadcrumb",
                                    "creator-nav",
                                    "header-search",
                                    "header-right",
                                ] {
                                    if !mounted(&rt, key) {
                                        continue;
                                    }
                                    let rect = element(&rt, key).rect;
                                    assert!(
                                        rect[0] >= prev_end - 0.5,
                                        "{key} starts at {} before previous end {prev_end} ({ctx})",
                                        rect[0]
                                    );
                                    assert!(
                                        rect[0] + rect[2] <= panel + 0.5,
                                        "{key} ends at {} past panel {panel} ({ctx})",
                                        rect[0] + rect[2]
                                    );
                                    prev_end = rect[0] + rect[2];
                                }
                                assert!(
                                    right_edge(&rt, "header-inspector") <= panel + 0.5,
                                    "header-inspector clipped past {panel} ({ctx})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tag_predicate_label_formats_exact_predicates_in_plain_language() {
        let mut s = DesktopState::default();
        s.tag_catalog.insert(
            phoenix_core::TagId(1),
            crate::state::TagDisplayInfo {
                name: "Lighting".to_string(),
                group: String::new(),
            },
        );
        assert_eq!(
            tag_predicate_label(&s, &phoenix_core::TagPredicate::Has(phoenix_core::TagId(1))),
            ("#Lighting".to_string(), false)
        );
        assert_eq!(
            tag_predicate_label(
                &s,
                &phoenix_core::TagPredicate::HasExact(phoenix_core::TagId(1))
            ),
            ("#Lighting (exact)".to_string(), false)
        );
        assert_eq!(
            tag_predicate_label(&s, &phoenix_core::TagPredicate::Not(phoenix_core::TagId(1))),
            ("−#Lighting".to_string(), true)
        );
        assert_eq!(
            tag_predicate_label(
                &s,
                &phoenix_core::TagPredicate::NotExact(phoenix_core::TagId(1))
            ),
            ("−#Lighting (exact)".to_string(), true)
        );
    }
}
