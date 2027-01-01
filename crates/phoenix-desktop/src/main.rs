//! `phoenix-desktop`: the Suzaku native desktop application (Rune; D5, D34, D38).
//!
//! The window has no OS titlebar: `main` opens it with a `rune::Titlebar` as tall as the
//! toolbar, and the toolbar (`header.rs`) is the titlebar band. It is a `.window_drag()`
//! region, so it moves the window and maximizes / restores on a double click. Rune keeps the
//! window's own controls over the band (the macOS traffic lights, the Windows and GNOME caption
//! buttons), and the toolbar pads itself clear of them with `Cx::chrome_insets()`. On X11 and
//! on Wayland compositors that draw their own frame (KDE, Sway, Hyprland), the native frame
//! stays.
//!
//! The shell composes every desktop surface in a full-bleed split-pane window: the docked
//! folder sidebar, the main content pane (the docked 42 pt toolbar + 34 pt filter strip over
//! the media grid), the docked inspector, the assistant pane, the lightbox viewer, the filter
//! popover, the command palette, the mobile pairing modal and the smart folder editor.
//!
//! With a library database, the app opens it on `All Items` in the justified layout. Without
//! one, `demo_state` supplies a deterministic, generic fixture (nested Photography /
//! Architecture / Motion / UI Design folders with mixed portrait, landscape, square, video and
//! GIF items) that carries no media files, so the headless snapshots render every screen
//! without a daemon:
//!
//! ```text
//! cargo run -p phoenix-desktop -- --snap /tmp/suzaku.png --scene set
//! ```
//!
//! Scenes: `sets`, `set`, `sets-light`, `set-light`, `assistant`, `viewer`, `palette`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

/// Only the dedicated MSIX build delegates updates and registration to Windows.
const MICROSOFT_STORE: bool = cfg!(all(windows, feature = "microsoft-store"));

mod actions;
mod actions_ui;
mod ai_keys;
mod ai_models;
mod ai_settings;
mod ai_settings_ui;
mod ai_vision;
mod annotation_cache;
mod app_control;
mod app_lock;
mod app_menu;
mod assets;
mod assistant;
mod assistant_llm;
mod auto_filing_ui;
mod auto_import;
mod autotagger;
mod backup_ui;
mod board;
mod board_export;
mod bookmark_preview;
mod command_palette;
mod comments_ui;
mod crash_reports;
mod crop_geom;
mod dialogs;
mod eagle_writeback;
mod edit_render;
mod fast_catalog;
mod fast_catalog_extra;
mod fast_tile_cache;
mod filter_ui;
mod filters;
mod folder_icons;
mod folder_scrub;
mod funscript;
mod grid;
mod grid_layout;
mod header;
mod header_menus;
mod image_search;
mod inspector;
#[cfg(test)]
mod integration_tests;
mod item_store;
mod library;
mod library_launch;
mod model_download;
mod open_link;
mod ops;
mod overlays;
mod panel_dock;
#[cfg(test)]
mod perf_guard;
#[cfg(test)]
mod perf_views;
mod plugin_jobs;
mod plugin_store_ui;
mod plugins;
mod popup;
mod prefs_ext;
mod prefs_lenient;
#[cfg(test)]
mod prefs_ui_tests;
mod prompt_tags;
mod quick_switcher;
mod runner_ui;
mod settings;
mod settings_sections;
mod shortcut_registry;
mod sidebar;
mod siglip2;
mod state;
mod tag_review;
mod tag_suggest;
mod tagger_config;
mod tap_debounce;
mod wd3;
use panel_dock::{DockEdge, DockHeader, DockPanel};
mod subfolder_dock;
use subfolder_dock::SubfolderDock;
mod theme;
mod tray_app;
mod tree_walk;
mod undo;
mod undo_journal;
mod unique_file;
mod updates;
mod video_scrub;
mod view_options;
mod viewer;
mod window_pin;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, ColorSwatch, ContentRating, EagleId, Folder,
    FolderId, Item, ItemId, MediaKind, Provenance, TagAssignment, TagId,
};
use phoenix_protocol::ItemSummary;
use rune::{
    AppSpec, Color, Cursor, Cx, Drag, El, HelpLook, Key, KeyEvent, Phase, Tx, Waker, col, el, icon,
    row, text,
};

use crate::library::LiveLibrary;
use crate::state::{
    ActiveView, AssistantMessage, DesktopState, FolderDisplayMeta, InspectorExtraMeta, LayoutMode,
    TagDisplayInfo,
};
use crate::theme as ui;
use crate::theme::{PhoenixTheme, TOOLBAR_HEIGHT, TYPE_META, TYPE_TITLE};

/// The product name on the window, the taskbar and in user-facing copy.
const APP_NAME: &str = "Suzaku";
/// Fixed demo timestamp so snapshots and tests stay byte-for-byte deterministic.
const DEMO_NOW_MS: i64 = 1_733_000_000_000;
/// The demo folder the folder scenes open (`Photography › Travel › Kyoto 2025`).
const DEMO_SET: FolderId = FolderId(100);
/// The demo folder whose subfolders the folder-grid scenes show (`Photography`).
const DEMO_PARENT_FOLDER: FolderId = FolderId(1);
/// Library-wide item count.
const DEMO_LIBRARY_ITEMS: u32 = 24_816;
/// Items in the open demo folder.
const DEMO_SET_ITEMS: u32 = 48;
/// The selected item's id.
const DEMO_SELECTED_ITEM: u32 = 15;

/// The whole window: the docked sidebar, the main workspace and any docked right split panes.
fn view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
    assets::begin_preview_frame();
    let window = window_content(state, cx)
        .on_key_up(|state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx| {
            board::handle_board_key_up(state, ev)
        })
        .on_window_focus(|state: &mut DesktopState, focused: bool, tx: &mut Tx| {
            if !focused {
                popup::dismiss(state, tx);
                state.board.space_panning = false;
            }
            window_pin::window_focus_changed(focused);
        });
    window_motion(popup::main_view(window, state), cx)
}

fn window_motion(window: El, cx: &Cx<DesktopState>) -> El {
    // Rune reduces motion to short fades by default. Under Reduce Motion,
    // mount and dismiss panels immediately, including rapid keyboard toggles.
    if cx.is_reduced_motion() {
        window.instant_changes().instant_entrances()
    } else {
        window
    }
}

fn window_content(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
    let theme = plugins::apply_plugin_theme_overrides(state, PhoenixTheme::from_state(state));
    cx.caption_color(theme.text_primary);
    cx.help_look(
        HelpLook::system(state.dark)
            .fill(theme.surface_elevated)
            .ink(theme.text_primary)
            .radius(ui::RADIUS_SMALL)
            .delay(0.30),
    );
    // The password lock replaces the whole window: nothing of the library stays on screen.
    if state.lock.locked {
        return app_lock::lock_screen_view(state, &theme, cx);
    }
    // The library is still opening (or failed to): nothing of it exists yet to show.
    if let Some(preparing) = &state.library_preparing {
        return library_launch::library_preparing_view(state, &theme, preparing);
    }
    if state.viewer_open {
        let viewer_el = viewer::viewer_view(state, &theme, cx);
        // Keep the media at one stable element path when a toast appears or disappears.
        let mut layer = col()
            .key("viewer-root-with-toast")
            .w_full()
            .h_full()
            .child(viewer_el);
        let (window_w, _) = cx.window_size();
        if state.click_through {
            layer = layer.child(click_through_pill(&theme, 0.0, window_w, 54.0));
        }
        if let Some(toast) = state.status_toast.as_deref() {
            let can_undo = state.status_toast_offers_undo();
            let can_reveal = state.toast_reveal_target().is_some();
            let has_filter_link = state.status_toast_filter.is_some();
            let toast_top_y = if state.click_through { 92.0 } else { 54.0 };
            layer = layer.child(status_toast(
                toast,
                can_undo,
                can_reveal,
                has_filter_link,
                &theme,
                0.0,
                window_w,
                toast_top_y,
            ));
        }
        // The `?` shortcut sheet (and any dialog) also opens over the Viewer.
        if state.dialog.is_some() {
            layer = layer.child(dialogs::dialog_view(state, &theme, cx));
        }
        let busy_top_y = if state.click_through { 130.0 } else { 92.0 };
        if let Some(chip) = actions_ui::busy_chip(state, &theme, 0.0, window_w, busy_top_y) {
            layer = layer.child(chip);
        }
        if state.quick_switcher.open {
            layer = layer.child(quick_switcher::quick_switcher_view(state, &theme, cx));
        }
        if state.actions.open {
            layer = layer.child(actions_ui::actions_panel_view(state, &theme, cx));
        }
        return layer;
    }

    let (window_w, window_h) = cx.window_size();
    let layout = DockLayout::new(state, window_w, window_h);
    let chrome = cx.chrome_insets();
    let side_avail_h = (window_h - 2.0 * theme::DOCK_INSET).max(120.0);
    let mut shell = row().key("phoenix-shell").w_full().h_full().fill(theme.bg);

    for (idx, col_spec) in layout.left_cols.iter().enumerate() {
        let is_leftmost = idx == 0;
        let is_solo_library = col_spec.panels.as_slice() == [DockPanel::Library];
        let col_w = col_spec.width;
        let lead = col_spec.lead;
        let min_w = col_spec.min_width;
        let max_w = col_spec.max_width;
        let def_w = col_spec.default_width;
        let panels = col_spec.panels.clone();
        let header = DockHeader {
            leading: if is_leftmost {
                chrome.leading.max(0.0)
            } else {
                0.0
            },
            auto_stacked: col_spec.auto_stacked,
            ..DockHeader::default()
        };
        if is_solo_library {
            shell = shell
                .child(
                    col()
                        .h_full()
                        .py(theme::DOCK_INSET)
                        .fill(theme.sidebar)
                        .child(sidebar::sidebar_view_in_stage(
                            state,
                            &theme,
                            cx,
                            col_w,
                            side_avail_h,
                            header,
                        )),
                )
                .child(pane_resize_handle(
                    "sidebar-resize-handle",
                    &theme,
                    true,
                    move |_| col_w,
                    move |s, w| {
                        let clamped = w.clamp(min_w, max_w);
                        lead.set_width(s, clamped);
                    },
                    def_w,
                ));
        } else {
            let stack_el = render_dock_column(
                state,
                &theme,
                cx,
                &panels,
                col_w,
                side_avail_h,
                header,
                DockEdge::Left,
                idx,
            );
            let dock_key = column_dock_key(DockEdge::Left, idx, &panels);
            let handle_key = column_handle_key(DockEdge::Left, idx, &panels);
            shell = shell
                .child(dock_left(dock_key, stack_el, &theme))
                .child(pane_resize_handle(
                    handle_key,
                    &theme,
                    true,
                    move |_| col_w,
                    move |s, w| {
                        let clamped = w.clamp(min_w, max_w);
                        for &p in &panels {
                            p.set_width(s, clamped);
                        }
                    },
                    def_w,
                ));
        }
    }

    if layout.bottom_cols.is_empty() {
        shell = shell.child(main_dock(state, &theme, cx));
    } else {
        let bottom_h = layout.bottom_height;
        let max_bottom_h = (window_h - 260.0).max(panel_dock::MIN_BOTTOM_HEIGHT);
        let group_count = layout.bottom_cols.len().max(1);
        let center_w = layout.span.1.max(280.0);
        let slot_w = ((center_w - (group_count.saturating_sub(1) as f32) * theme::DOCK_INSET)
            / group_count as f32)
            .max(240.0);
        let mut bottom_band = row()
            .key("bottom-dock")
            .w_full()
            .h(bottom_h)
            .px(theme::DOCK_INSET)
            .pb(theme::DOCK_INSET)
            .gap(theme::DOCK_INSET);
        for (idx, panels) in layout.bottom_cols.iter().enumerate() {
            let slot_el = render_dock_column(
                state,
                &theme,
                cx,
                panels,
                slot_w,
                (bottom_h - theme::DOCK_INSET).max(120.0),
                DockHeader::default(),
                DockEdge::Bottom,
                idx,
            );
            let dock_key = column_dock_key(DockEdge::Bottom, idx, panels);
            bottom_band = bottom_band.child(dock_bottom(dock_key, slot_el, &theme));
        }
        let center = col()
            .key("center-column")
            .grow(1.0)
            .h_full()
            .min_w(0.0)
            .min_h(0.0)
            .child(main_dock(state, &theme, cx))
            .child(bottom_resize_handle(&theme, bottom_h, max_bottom_h))
            .child(bottom_band);
        shell = shell.child(center);
    }

    let right_len = layout.right_cols.len();
    for (idx, col_spec) in layout.right_cols.iter().enumerate() {
        let is_rightmost = idx + 1 == right_len;
        let col_w = col_spec.width;
        let min_w = col_spec.min_width;
        let max_w = col_spec.max_width;
        let def_w = col_spec.default_width;
        let panels = col_spec.panels.clone();
        let stack_el = render_dock_column(
            state,
            &theme,
            cx,
            &panels,
            col_w,
            side_avail_h,
            DockHeader {
                trailing: if is_rightmost {
                    chrome.trailing.max(0.0)
                } else {
                    0.0
                },
                auto_stacked: col_spec.auto_stacked,
                ..DockHeader::default()
            },
            DockEdge::Right,
            idx,
        );
        let dock_key = column_dock_key(DockEdge::Right, idx, &panels);
        let handle_key = column_handle_key(DockEdge::Right, idx, &panels);
        shell = shell
            .child(pane_resize_handle(
                handle_key,
                &theme,
                false,
                move |_| col_w,
                move |s, w| {
                    let clamped = w.clamp(min_w, max_w);
                    for &p in &panels {
                        p.set_width(s, clamped);
                    }
                },
                def_w,
            ))
            .child(dock(dock_key, stack_el, &theme));
    }

    let mut root = col()
        .key("phoenix-root")
        .w_full()
        .h_full()
        .fill(theme.bg)
        .child(shell);

    match state.filter_ui.menu {
        Some(header_menus::HeaderMenu::Scope) => {
            root = root.child(header_menus::scope_popover(state, &theme));
        }
        Some(header_menus::HeaderMenu::ImageSearch) => {
            root = root.child(header_menus::image_search_popover(state, &theme));
        }
        Some(header_menus::HeaderMenu::View) => {
            root = root.child(header_menus::view_popover(state, &theme, cx));
        }
        None => {}
    }
    if state.crumb_popover_open {
        root = root.child(header::crumb_ancestry_popover(state, &theme));
    }
    if state.plugin_toolbar_menu_open {
        root = root.child(header::plugin_actions_popover(state, &theme));
    }
    if state.runner_popover_open {
        root = root.child(runner_ui::runner_popover(state, &theme));
    }
    if state.runner_panel.is_some() {
        root = root.child(runner_ui::runner_panel_view(state, &theme, cx));
    }
    if state.search_autocomplete_open && (state.search_focused || state.search_ac_hovered) {
        root = root.child(header::search_autocomplete_popover(state, &theme));
    }
    if state.tag_popup_visible() {
        root = root.child(tag_suggest::tag_popup_view(state, &theme));
    }
    if state.filter_popover_open {
        root = root.child(command_palette::filter_popover_view(state, &theme, cx));
    }
    if state.dialog.is_some() {
        root = root.child(dialogs::dialog_view(state, &theme, cx));
    }
    if state.actions.open {
        root = root.child(actions_ui::actions_panel_view(state, &theme, cx));
    }
    if state.smart_folder_editor_open {
        root = root.child(command_palette::smart_folder_editor_view(state, &theme, cx));
    }
    if state.command_palette_open {
        root = root.child(command_palette::command_palette_view(state, &theme, cx));
    }
    if state.quick_switcher.open {
        root = root.child(quick_switcher::quick_switcher_view(state, &theme, cx));
    }
    if state.settings_open {
        root = root.child(settings::settings_modal_view(state, &theme, cx));
    }
    // Pair Mobile overlays Settings when opened from Settings → MCP & Mobile Sync, so it mounts
    // after Settings to stack and hit-test above it.
    if state.pairing_modal_open {
        root = root.child(command_palette::pairing_modal_view(state, &theme, cx));
    }
    if state.library_switcher_open {
        root = root.child(sidebar::library_switcher_popover(state, &theme));
    }
    if state.app_menu.open {
        root = root.child(app_menu::app_menu_view(state, &theme));
    }
    if state.app_menu.about_open {
        root = root.child(app_menu::about_view(state, &theme));
    }
    if let Some(badge) = header::zoom_badge_view(state, &theme) {
        root = root.child(badge);
    }
    if state.drop_hover {
        root = root.child(drop_overlay(&theme));
    }
    let base_top_y = if state.filter_bar_open || header::filters_active(state) {
        88.0
    } else {
        52.0
    };
    let (panel_left, panel_w) = main_panel_span(state, window_w);
    if state.click_through {
        root = root.child(click_through_pill(&theme, panel_left, panel_w, base_top_y));
    }
    if let Some(toast) = state.status_toast.as_deref() {
        let can_undo = state.status_toast_offers_undo();
        let can_reveal = state.toast_reveal_target().is_some();
        let has_filter_link = state.status_toast_filter.is_some();
        let top_y = if state.click_through {
            base_top_y + 38.0
        } else {
            base_top_y
        };
        root = root.child(status_toast(
            toast,
            can_undo,
            can_reveal,
            has_filter_link,
            &theme,
            panel_left,
            panel_w,
            top_y,
        ));
    }
    if state.actions.running || state.board.is_exporting() {
        let top_y = if state.click_through {
            base_top_y + 76.0
        } else {
            base_top_y + 38.0
        };
        if let Some(chip) = actions_ui::busy_chip(state, &theme, panel_left, panel_w, top_y) {
            root = root.child(chip);
        }
    }
    // Files dropped anywhere on the window are imported (copied into Suzaku's own uploads).
    root.on_drop_files(|s: &mut DesktopState, files, _tx| {
        s.drop_hover = false;
        if s.is_locked() || s.reject_if_read_only("import files") {
            return;
        }
        s.import_paths(files.to_vec());
    })
    .on_drop_hover(|s: &mut DesktopState, over, _tx| s.drop_hover = over)
}

/// The "drop to import" veil shown while files are dragged over the window.
fn drop_overlay(theme: &PhoenixTheme) -> El {
    col()
        .key("drop-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .gap(ui::GAP_INLINE)
        .fill(theme.scrim)
        .raise()
        .child(icon(&assets::IMPORT, 34.0).color(theme.on_scrim))
        .child(
            text("Drop to import into Suzaku")
                .key("drop-overlay-title")
                .font(TYPE_TITLE)
                .color(theme.on_scrim),
        )
        .child(
            text("Files are copied into this library. Imported folders keep their names and subfolders.")
                .key("drop-overlay-hint")
                .font(TYPE_META)
                .color(theme.on_scrim),
        )
}

/// Sculpted D34 architectural gallery canvas sitting on the deep chassis beside the borderless
/// sidebar: continuous rounded corners, top-lit machined specular rim, and subtle depth elevation.
fn main_dock(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    // Compute the scroll geometry before deciding where to put sibling controls.
    let grid = grid::grid_view(state, theme, cx);
    let mut panel = col()
        .key("main-panel")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_PANEL)
        .fill(theme.surface)
        .border_gradient(
            1.0,
            if theme.dark {
                crate::theme::rgba(255, 255, 255, 0.12)
            } else {
                crate::theme::rgba(15, 23, 42, 0.09)
            },
            if theme.dark {
                crate::theme::rgba(255, 255, 255, 0.035)
            } else {
                crate::theme::rgba(15, 23, 42, 0.05)
            },
        )
        .shadow(
            4.0,
            18.0,
            if theme.dark {
                crate::theme::rgba(0, 0, 0, 0.36)
            } else {
                crate::theme::rgba(15, 23, 42, 0.07)
            },
        )
        .instant_changes()
        .child(header::header_view(state, theme, cx))
        .child(grid);
    if !theme.dark {
        panel = panel.shadow(1.0, 3.0, crate::theme::rgba(15, 23, 42, 0.05));
    }

    col()
        .key("main-dock")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .padding(theme::DOCK_INSET)
        .instant_changes()
        .child(panel)
}

/// Interactive 4 pt drag-resize splitter between docked panes (left sidebar, inspector, assistant).
/// Smooth 1:1 dragging via `El::on_drag`, column-resize cursor, subtle accent hover cue, and
/// double-click to reset to default width.
fn pane_resize_handle(
    key: &'static str,
    theme: &PhoenixTheme,
    grows_right: bool,
    read: impl Fn(&DesktopState) -> f32 + Copy + 'static,
    write: impl Fn(&mut DesktopState, f32) + 'static,
    default_width: f32,
) -> El {
    let write = std::rc::Rc::new(write);
    let write_dbl = std::rc::Rc::clone(&write);
    el().key(key)
        .w(theme::HANDLE_WIDTH)
        .h_full()
        .fill(Color::TRANSPARENT)
        .hover_fill(theme.accent.alpha(0.42))
        .press_fill(theme.accent.alpha(0.68))
        .cursor(Cursor::ResizeColumn)
        .help("Drag to resize · Double-click to reset")
        .on_double_press(move |s: &mut DesktopState| {
            write_dbl(s, default_width);
        })
        .on_drag(
            move |s: &mut DesktopState, drag: &mut Drag, _tx| match drag.phase {
                Phase::Down => {
                    drag.data = read(s);
                }
                Phase::Move => {
                    let delta = if grows_right { drag.dx } else { -drag.dx };
                    write(s, drag.data + delta);
                }
                Phase::Up => {
                    if drag.cancelled() {
                        write(s, drag.data);
                    }
                }
            },
        )
}

/// Interactive horizontal splitter above the bottom dock band: drag up to grow, double-click to reset.
fn bottom_resize_handle(theme: &PhoenixTheme, current_h: f32, max_h: f32) -> El {
    el().key("bottom-dock-resize-handle")
        .w_full()
        .h(theme::HANDLE_WIDTH)
        .fill(Color::TRANSPARENT)
        .hover_fill(theme.accent.alpha(0.42))
        .press_fill(theme.accent.alpha(0.68))
        .cursor(Cursor::ResizeRow)
        .help("Drag to resize bottom dock · Double-click to reset")
        .on_double_press(|s: &mut DesktopState| {
            s.prefs.panel_docks.bottom_height = panel_dock::DEFAULT_BOTTOM_HEIGHT;
            s.save_prefs();
        })
        .on_drag(
            move |s: &mut DesktopState, drag: &mut Drag, _tx| match drag.phase {
                Phase::Down => {
                    drag.data = current_h;
                }
                Phase::Move => {
                    s.prefs.panel_docks.bottom_height =
                        (drag.data - drag.dy).clamp(panel_dock::MIN_BOTTOM_HEIGHT, max_h);
                }
                Phase::Up => {
                    if drag.cancelled() {
                        s.prefs.panel_docks.bottom_height = drag.data;
                    }
                    s.save_prefs();
                }
            },
        )
}

fn dock_sheet(key: &'static str, panel: El, theme: &PhoenixTheme) -> El {
    let mut sheet = row()
        .key(format!("{key}-sheet"))
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_PANEL)
        .fill(theme.sidebar)
        .border_gradient(
            1.0,
            if theme.dark {
                crate::theme::rgba(255, 255, 255, 0.12)
            } else {
                crate::theme::rgba(15, 23, 42, 0.09)
            },
            if theme.dark {
                crate::theme::rgba(255, 255, 255, 0.035)
            } else {
                crate::theme::rgba(15, 23, 42, 0.05)
            },
        )
        .shadow(
            4.0,
            18.0,
            if theme.dark {
                crate::theme::rgba(0, 0, 0, 0.36)
            } else {
                crate::theme::rgba(15, 23, 42, 0.07)
            },
        )
        .child(panel);
    if !theme.dark {
        sheet = sheet.shadow(1.0, 3.0, crate::theme::rgba(15, 23, 42, 0.05));
    }
    sheet
}

/// A sculpted architectural right-hand studio sheet matching `main-panel`.
fn dock(key: &'static str, panel: El, theme: &PhoenixTheme) -> El {
    row()
        .key(key)
        .h_full()
        .min_h(0.0)
        .py(theme::DOCK_INSET)
        .pr(theme::DOCK_INSET)
        .child(dock_sheet(key, panel, theme))
}

fn dock_left(key: &'static str, panel: El, theme: &PhoenixTheme) -> El {
    row()
        .key(key)
        .h_full()
        .min_h(0.0)
        .py(theme::DOCK_INSET)
        .pl(theme::DOCK_INSET)
        .child(dock_sheet(key, panel, theme))
}

fn dock_bottom(key: &'static str, panel: El, theme: &PhoenixTheme) -> El {
    row()
        .key(key)
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(dock_sheet(key, panel, theme))
}

fn column_dock_key(edge: DockEdge, idx: usize, panels: &[DockPanel]) -> &'static str {
    if panels.len() == 1 {
        return match panels[0] {
            DockPanel::Library => "sidebar-dock",
            DockPanel::Viewer => "viewer-pane-dock",
            DockPanel::Info => "inspector-dock",
            DockPanel::Assistant => "assistant-dock",
        };
    }
    match (edge, idx) {
        (DockEdge::Right, 0) => "studio-dock",
        (DockEdge::Right, 1) => "studio-dock-1",
        (DockEdge::Left, 0) => "left-stack-dock",
        (DockEdge::Bottom, 0) => "bottom-stack-dock",
        _ => "panel-stack-dock",
    }
}

fn column_handle_key(edge: DockEdge, idx: usize, panels: &[DockPanel]) -> &'static str {
    if panels.len() == 1 {
        return match panels[0] {
            DockPanel::Library => "sidebar-resize-handle",
            DockPanel::Viewer => "viewer-pane-resize-handle",
            DockPanel::Info => "inspector-resize-handle",
            DockPanel::Assistant => "assistant-resize-handle",
        };
    }
    match (edge, idx) {
        (DockEdge::Right, 0) => "studio-resize-handle",
        (DockEdge::Right, 1) => "studio-resize-handle-1",
        (DockEdge::Left, 0) => "left-stack-resize-handle",
        _ => "panel-stack-resize-handle",
    }
}

fn render_dock_panel(
    panel: DockPanel,
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
    width: f32,
    height: f32,
    header: DockHeader,
) -> El {
    match panel {
        DockPanel::Library => {
            sidebar::sidebar_view_in_stage(state, theme, cx, width, height, header).h(height)
        }
        DockPanel::Viewer => {
            viewer::docked_viewer_in_stage_with_insets(state, theme, cx, width, height, header)
                .h(height)
                .clip_soft(0.0)
        }
        DockPanel::Info => {
            inspector::inspector_view_with_insets(state, theme, cx, width, header).h(height)
        }
        DockPanel::Assistant => {
            assistant::assistant_in_stage_with_insets(state, theme, cx, width, height, header)
                .h(height)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_dock_column(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
    panels: &[DockPanel],
    width: f32,
    total_height: f32,
    header: DockHeader,
    edge: DockEdge,
    idx: usize,
) -> El {
    if panels.len() == 1 {
        let mut el = render_dock_panel(panels[0], state, theme, cx, width, total_height, header);
        if edge == DockEdge::Bottom {
            el = el.w_full().min_w(0.0);
        }
        return el;
    }
    let stack_key = match (edge, idx) {
        (DockEdge::Right, 0) => "studio-stack",
        (DockEdge::Left, 0) => "left-stack",
        (DockEdge::Bottom, 0) => "bottom-stack",
        _ => "panel-stack",
    };
    let count = panels.len().max(1) as f32;
    let each_h = (total_height / count).max(100.0);
    let mut stack = col().key(stack_key).h_full().min_h(0.0);
    stack = if edge == DockEdge::Bottom {
        stack.w_full().min_w(0.0)
    } else {
        stack.w(width)
    };
    for (i, &panel) in panels.iter().enumerate() {
        let panel_header = if i == 0 {
            header
        } else {
            DockHeader::default()
        };
        let mut child = render_dock_panel(panel, state, theme, cx, width, each_h, panel_header);
        if edge == DockEdge::Bottom {
            child = child.w_full().min_w(0.0);
        }
        if i > 0 {
            child = child.border_sides([1.0, 0.0, 0.0, 0.0], theme.border);
        }
        stack = stack.child(child);
    }
    stack
}

/// Plain-language persistent exit cue shown whenever Click-Through Overlay is active.
const CLICK_THROUGH_EXIT_CUE: &str = "Click-Through On · Click Suzaku tray icon to exit";

/// Persistent, non-interactive Liquid Glass exit cue rendered below the header bar whenever
/// Click-Through Overlay is active. Completely independent of `status_toast` so it stays visible
/// past toast auto-dismissal and is never overwritten by subsequent notices.
fn click_through_pill(theme: &PhoenixTheme, left_x: f32, span_w: f32, top_y: f32) -> El {
    let pill = row()
        .key("click-through-pill")
        .role("status")
        .label(CLICK_THROUGH_EXIT_CUE)
        .max_w((span_w - 24.0).max(0.0))
        .h(32.0)
        .px(14.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(16.0)
        .fill(theme.glass_bg)
        .backdrop_blur(22.0)
        .border_gradient(
            1.0,
            theme.accent.alpha(if theme.dark { 0.45 } else { 0.35 }),
            theme.border,
        )
        .shadow(8.0, 24.0, panel_shadow(theme))
        .child(icon(&assets::CURSOR_ARROW, 13.0).color(theme.accent))
        .child(
            text(CLICK_THROUGH_EXIT_CUE)
                .key("click-through-pill-text")
                .min_w(0.0)
                .shrink()
                .truncate()
                .font(TYPE_META)
                .color(theme.text_primary),
        );

    row()
        .key("click-through-pill-layer")
        .absolute(left_x, top_y)
        .w(span_w.max(0.0))
        .h(32.0)
        .justify_center()
        .items_center()
        .raise()
        .child(pill)
}

/// Actionable Liquid Glass status toast pinned cleanly at TOP-CENTER below the header bar (zero
/// overlap with the floating Liquid Glass bottom island, filmstrip, or video transport capsule!),
/// featuring a one-click `Undo` pill whenever an undoable edit is on the stack, a `Reveal` pill
/// after moodboard export completion, plus `×` dismiss.
#[allow(clippy::too_many_arguments)]
fn status_toast(
    message: &str,
    can_undo: bool,
    can_reveal: bool,
    has_filter_link: bool,
    theme: &PhoenixTheme,
    left_x: f32,
    span_w: f32,
    top_y: f32,
) -> El {
    let mut pill = row()
        .key("status-toast")
        .role("status")
        .label(message)
        .max_w((span_w - 24.0).max(0.0))
        .h(32.0)
        .pl(14.0)
        .pr(8.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(16.0)
        .fill(theme.glass_bg)
        .backdrop_blur(22.0)
        .border_gradient(
            1.0,
            if theme.dark {
                crate::theme::rgba(255, 255, 255, 0.18)
            } else {
                crate::theme::rgba(15, 23, 42, 0.10)
            },
            theme.border,
        )
        .shadow(8.0, 24.0, panel_shadow(theme))
        .transition(rune::Transition::opacity())
        .transition_motion(theme::APPEAR, theme::DISMISS)
        .child(
            text(message.to_string())
                .key("status-toast-text")
                .min_w(0.0)
                .shrink()
                .truncate()
                .help(message.to_string())
                .font(TYPE_META)
                .color(theme.text_primary),
        );
    if has_filter_link {
        pill = pill
            .help("Click to clear this filter")
            .hover_brightness(1.06)
            .on_press(|s: &mut DesktopState| s.dismiss_status_toast());
    }
    if can_undo {
        pill = pill.child(
            row()
                .key("status-toast-undo")
                .h(22.0)
                .px(9.0)
                .center()
                .radius(11.0)
                .role("button")
                .label("Undo")
                .help("Undo")
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.accent_fill)
                .hover_brightness(1.08)
                .on_press(|s: &mut DesktopState| {
                    s.undo_from_toast();
                })
                .child(
                    text("Undo")
                        .font(crate::theme::TYPE_MICRO_SEMIBOLD)
                        .color(theme.on_accent),
                ),
        );
    }
    if can_reveal {
        pill = pill.child(
            row()
                .key("status-toast-reveal")
                .h(22.0)
                .px(9.0)
                .center()
                .radius(11.0)
                .role("button")
                .label("Reveal")
                .help("Reveal exported file in file manager")
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.accent_fill)
                .hover_brightness(1.08)
                .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                    s.reveal_from_toast(tx);
                })
                .child(
                    text("Reveal")
                        .font(crate::theme::TYPE_MICRO_SEMIBOLD)
                        .color(theme.on_accent),
                ),
        );
    }
    pill = pill.child(
        el().key("status-toast-dismiss")
            .size(24.0, 24.0)
            .center()
            .radius(10.0)
            .role("button")
            .label(if has_filter_link {
                "Clear filter"
            } else {
                "Dismiss"
            })
            .help(if has_filter_link {
                "Clear filter and dismiss"
            } else {
                "Dismiss"
            })
            .focusable(true)
            .press_scale(0.96)
            .hover_fill(theme.hover)
            .on_press(|s: &mut DesktopState| s.dismiss_status_toast())
            .child(icon(&assets::X_MARK, theme::ICON_INLINE).color(theme.text_tertiary)),
    );

    row()
        .key("status-toast-layer")
        .absolute(left_x, top_y)
        .w(span_w.max(0.0))
        .h(32.0)
        .justify_center()
        .items_center()
        .raise()
        .child(pill)
}

/// One side column (Left or Right) holding 1 normal panel or 2+ vertically stacked panels.
#[derive(Clone)]
struct DockColumn {
    panels: Vec<DockPanel>,
    auto_stacked: bool,
    lead: DockPanel,
    width: f32,
    min_width: f32,
    max_width: f32,
    default_width: f32,
    gap: f32,
}

impl DockColumn {
    fn from_group(state: &DesktopState, edge: DockEdge, panels: Vec<DockPanel>) -> Self {
        use theme::{DOCK_INSET, HANDLE_WIDTH};
        let lead = panels[0];
        let min_width = panels
            .iter()
            .map(|p| p.min_width())
            .fold(204.0_f32, f32::max);
        let max_width = panels
            .iter()
            .map(|p| p.max_width())
            .fold(420.0_f32, f32::max);
        let default_width = panels
            .iter()
            .map(|p| p.default_width())
            .fold(240.0_f32, f32::max);
        let desired = panels
            .iter()
            .map(|p| p.current_width(state))
            .fold(0.0_f32, f32::max)
            .clamp(min_width, max_width);
        let gap = if edge == DockEdge::Left && panels.as_slice() == [DockPanel::Library] {
            HANDLE_WIDTH
        } else {
            DOCK_INSET + HANDLE_WIDTH
        };
        Self {
            panels,
            auto_stacked: false,
            lead,
            width: desired,
            min_width,
            max_width,
            default_width,
            gap,
        }
    }

    /// Stack from the outside edge inward, preserving the order within saved stacks.
    fn auto_stack(state: &DesktopState, edge: DockEdge, columns: &mut Vec<Self>) {
        if columns.len() < 2 {
            return;
        }
        if edge == DockEdge::Right {
            columns.reverse();
        }
        let panels = columns.drain(..).flat_map(|column| column.panels).collect();
        let mut stack = Self::from_group(state, edge, panels);
        stack.auto_stacked = true;
        columns.push(stack);
    }
}

/// One width/height budget for the shell, toolbar, media packing and transient overlays.
/// Supports flexible Left, Right, and Bottom docking plus vertical stacking of panels.
struct DockLayout {
    left_cols: Vec<DockColumn>,
    right_cols: Vec<DockColumn>,
    bottom_cols: Vec<Vec<DockPanel>>,
    bottom_height: f32,
    span: (f32, f32),
}

impl DockLayout {
    fn new(state: &DesktopState, window: f32, window_h: f32) -> Self {
        use theme::DOCK_INSET;
        const MIN_PANEL: f32 = 368.0;

        let docks = &state.prefs.panel_docks;
        let mut left_cols: Vec<DockColumn> = docks
            .groups_on(DockEdge::Left, |p| p.is_open(state))
            .into_iter()
            .map(|g| DockColumn::from_group(state, DockEdge::Left, g))
            .collect();
        let mut right_cols: Vec<DockColumn> = docks
            .groups_on(DockEdge::Right, |p| p.is_open(state))
            .into_iter()
            .map(|g| DockColumn::from_group(state, DockEdge::Right, g))
            .collect();
        let bottom_cols = docks.groups_on(DockEdge::Bottom, |p| p.is_open(state));

        let budget = (window - MIN_PANEL - 2.0 * DOCK_INSET).max(0.0);
        let total_needed = |ls: &[DockColumn], rs: &[DockColumn]| -> f32 {
            ls.iter().map(|c| c.width + c.gap).sum::<f32>()
                + rs.iter().map(|c| c.width + c.gap).sum::<f32>()
        };

        // Use the same width budget for both edges without changing saved placements.
        if total_needed(&left_cols, &right_cols) > budget {
            DockColumn::auto_stack(state, DockEdge::Left, &mut left_cols);
            DockColumn::auto_stack(state, DockEdge::Right, &mut right_cols);
        }

        // If still wider than budget, shrink columns proportionally down to their minimums.
        let over = total_needed(&left_cols, &right_cols) - budget;
        if over > 0.0 {
            let slack: f32 = left_cols
                .iter()
                .chain(right_cols.iter())
                .map(|c| (c.width - c.min_width).max(0.0))
                .sum();
            if slack > 0.0 {
                let ratio = (over / slack).min(1.0);
                for c in left_cols.iter_mut().chain(right_cols.iter_mut()) {
                    let drop = (c.width - c.min_width).max(0.0) * ratio;
                    c.width = (c.width - drop).max(c.min_width);
                }
            }
        }

        let left_used: f32 = left_cols.iter().map(|c| c.width + c.gap).sum();
        let right_used: f32 = right_cols.iter().map(|c| c.width + c.gap).sum();
        let bottom_height = if bottom_cols.is_empty() {
            0.0
        } else {
            let max_h = (window_h - 260.0).max(panel_dock::MIN_BOTTOM_HEIGHT);
            docks
                .bottom_height
                .clamp(panel_dock::MIN_BOTTOM_HEIGHT, max_h)
        };

        Self {
            left_cols,
            right_cols,
            bottom_cols,
            bottom_height,
            span: (
                left_used + DOCK_INSET,
                (window - left_used - right_used - 2.0 * DOCK_INSET).max(0.0),
            ),
        }
    }
}

fn main_panel_span(state: &DesktopState, window_w: f32) -> (f32, f32) {
    DockLayout::new(state, window_w, 900.0).span
}

fn panel_shadow(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.44,
        }
    } else {
        Color {
            r: 0.06,
            g: 0.09,
            b: 0.16,
            a: 0.10,
        }
    }
}

/// Application-wide keyboard shortcuts:
/// - `Ctrl/Cmd+K`: Command Palette
/// - `Ctrl/Cmd+J`: Quick Switcher (folders, tags and Smart Folders)
/// - `Ctrl/Cmd+F` (and `/`): Focus the toolbar search field with autocomplete
/// - `Ctrl/Cmd+V`: Import pasted file paths or `http(s)://` URLs (no text field focused)
/// - `Ctrl/Cmd+Shift+F`: Toggle the filter strip
/// - `Ctrl/Cmd+Shift+D`: Open the duplicate finder
/// - `Ctrl/Cmd+A`: Select every item of the current list (straight from the id snapshot)
/// - `Alt+Left` / `Alt+Right`: Navigate back / forward
/// - `F` / `F11`: Toggle native full screen (opens the Viewer when an item is selected)
/// - `Space`: Quick Look toggle (open/close the Viewer on the selected item)
/// - `Enter`: Open the selected item in the Viewer
/// - `Escape`: Exit full screen → close modals/viewer → clear selection
/// - `←/→/↑/↓` & `J/K`: Step item selection
/// - `[` / `]` & `Shift+[` / `Shift+]`: Open the previous / next sibling folder / parent's sibling
///   (always through `open_folder_generic`, so the view, history, folder bar and query follow)
/// - `Home` / `End` / `PageUp` / `PageDown`: Scroll the item list to the top / bottom / by a page
/// - `0`–`5`: Rate the selected item (`0` fits the image in the Viewer)
/// - `C`: Toggle grid captions
/// - `I`: Toggle Inspector (or the Viewer inspector)
/// - `L`: Toggle Favourite
/// - `R`: Rotate 90° CW in the Viewer, or open a random folder in the grid
/// - `H`: Flip horizontal in the Viewer
/// - `S`: Toggle slideshow in the Viewer
/// - `Tab`: Toggle distraction-free chrome in the Viewer
/// - `Delete`: Move the selected item(s) to the Suzaku Trash in one batch (source files untouched)
/// - `T`: Toggle dark / light theme
/// - `Ctrl/Cmd+Z`: Undo the last edit · `Ctrl/Cmd+Shift+Z` / `Ctrl/Cmd+Y`: Redo
/// - `M`: Quick Move / add the selection to a folder (fuzzy folder search)
/// - `Ctrl/Cmd+I`: Import files (or drop files on the window)
/// - `Ctrl/Cmd+Shift+E`: Export the selection (files, CSV, Markdown)
/// - `?`: Keyboard shortcut cheat sheet
fn on_key(state: &mut DesktopState, event: &KeyEvent, tx: &mut Tx) -> bool {
    let handled = on_key_inner(state, event, tx);
    if state.settings_open && state.viewer_open {
        viewer::leave_for_panel(state, tx);
    }
    // A shortcut that opened an overlay closes the one that was open.
    state.arbitrate_overlays();
    handled
}

fn on_key_inner(state: &mut DesktopState, event: &KeyEvent, tx: &mut Tx) -> bool {
    // The password lock beats everything, a half-finished shortcut capture included (otherwise
    // the first password characters would be bound, and saved, as a shortcut). Only the unlock
    // field and Ctrl+Q work.
    if state.lock.locked {
        if is_quit_shortcut(event) {
            state.flush_dirty_boards_save();
            phoenix_ai::llama_runtime::kill_all_servers();
            plugin_jobs::global().shutdown();
            tx.quit();
            return true;
        }
        return app_lock::locked_key(state, event);
    }
    let typing = tx.focused().is_some_and(is_text_field_key);
    // Lock Now beats a shortcut capture in progress (locking clears it), except while the
    // capture is rebinding Lock Now itself. A chord without Ctrl/Cmd/Alt (a plain key someone
    // rebound it to) must not fire while typing in a text field.
    let plain_chord = !(event.mods.cmd || event.mods.ctrl || event.mods.alt);
    if state.capturing_shortcut != Some(crate::state::ShortcutAction::LockNow)
        && !(typing && plain_chord)
        && state.matches_shortcut(crate::state::ShortcutAction::LockNow, event)
    {
        state.lock_now();
        return true;
    }
    // Active shortcut rebinding in Settings → Shortcuts captures the next key press.
    if let Some(action) = state.capturing_shortcut {
        if matches!(&event.key, Key::Escape) {
            state.capturing_shortcut = None;
            return true;
        }
        if let Some(chord) = crate::state::KeyChord::from_key_event(event) {
            state.bind_shortcut(action, chord);
        }
        return true;
    }
    // Recording an action's keyboard shortcut in the Actions editor captures the next chord.
    if actions_ui::capture_shortcut_key(state, event) {
        return true;
    }
    // Ctrl/Cmd+Q always quits, also with Keep Running in Background on (closing only hides).
    if is_quit_shortcut(event) {
        state.flush_dirty_boards_save();
        phoenix_ai::llama_runtime::kill_all_servers();
        plugin_jobs::global().shutdown();
        tx.quit();
        return true;
    }
    // While a library opens (launch or switch) its window is a card: no shortcut may act on
    // the library that is still behind it.
    if state.library_preparing.is_some() {
        return false;
    }
    // An open dialog owns the keyboard: only Escape reaches the window shortcuts. It comes
    // before every overlay (the app menu, About, F10) so a menu can never act, or open, while
    // a confirmation is pending.
    if state.dialog.is_some() {
        return global_shortcut(state, event);
    }
    // F10 opens the app menu; while it is open it owns the keyboard (arrows, Enter, Escape),
    // except another overlay's shortcut, which replaces it.
    if state.app_menu.open {
        if state.overlay_switch_key(event) {
            return true;
        }
        return app_menu::menu_key(state, event, tx);
    }
    if !typing
        && matches!(&event.key, Key::Function(10))
        && !state.app_menu.about_open
        && !state.pairing_modal_open
    {
        app_menu::open_menu_from_keyboard(state);
        return true;
    }
    // The About dialog is modal: Escape closes it, another overlay's shortcut replaces it, and
    // every other key is swallowed (Delete would otherwise trash the hidden grid selection).
    if state.app_menu.about_open {
        if matches!(&event.key, Key::Escape) {
            state.app_menu.about_open = false;
        } else {
            state.overlay_switch_key(event);
        }
        return true;
    }
    // Another overlay's shortcut pressed inside an open one switches to it (never stacks).
    if state.overlay_switch_key(event) {
        return true;
    }
    // A plugin panel owns its controls. In particular Space and Delete must never
    // act on the library behind a form or on a hidden player.
    if state.runner_panel.is_some() {
        if matches!(event.key, Key::Escape) {
            state.close_runner_panel();
        }
        return true;
    }
    // The Quick Switcher owns the keyboard while it is open: no grid shortcut may fire.
    if state.quick_switcher.open {
        return quick_switcher::global_key(state, event, tx);
    }
    // The Actions panel owns the keyboard while it is open: nothing may reach the grid behind
    // it (arrows, Enter, Delete, rating digits…), or Run would apply to a moved selection.
    if state.actions.open {
        return actions_ui::panel_key(state, event, tx);
    }
    // Import Files… (needs the window's file dialog). Text fields take Ctrl+Z,
    // Ctrl+Y and friends themselves; Import reaches the window from them, so it waits.
    // Up / Down step through the (filtered) Settings tabs, also from the filter field.
    if state.settings_open
        && !state.pairing_modal_open
        && matches!(&event.key, Key::Up | Key::Down)
        && !(event.mods.cmd || event.mods.ctrl || event.mods.alt || event.mods.shift)
        && (!typing || tx.focused() == Some("settings-filter-input"))
    {
        settings::step_settings_tab(state, matches!(&event.key, Key::Down));
        return true;
    }
    if !typing
        && !state.viewer_open
        && !state.settings_open
        && !state.pairing_modal_open
        && state.matches_shortcut(crate::state::ShortcutAction::ImportFiles, event)
    {
        if !state.reject_if_read_only("import files") {
            state.begin_import(tx);
        }
        return true;
    }
    // Detach / close detached Viewer window (needs `tx` to spawn/focus the shared OS window).
    if !typing
        && !state.command_palette_open
        && !state.settings_open
        && !state.filter_popover_open
        && !state.smart_folder_editor_open
        && !state.pairing_modal_open
        && state.matches_shortcut(crate::state::ShortcutAction::DetachViewer, event)
    {
        if state.viewer_detached {
            viewer::close_detached_viewer(state);
        } else {
            viewer::open_detached_viewer(state, tx);
        }
        return true;
    }
    if !typing
        && !state.viewer_open
        && !state.command_palette_open
        && !state.settings_open
        && !state.filter_popover_open
        && !state.smart_folder_editor_open
        && !state.pairing_modal_open
        && (state.matches_shortcut(crate::state::ShortcutAction::FocusSearch, event)
            || is_focus_search_chord(event))
    {
        state.search_focused = true;
        state.search_autocomplete_open = true;
        state.search_ac_navigated = false;
        state.refresh_search_ac_cache();
        tx.focus_when_shown("header-search-input", false);
        return true;
    }
    // Ctrl/Cmd+V while the image-search panel is open searches by the clipboard image.
    if !typing
        && is_paste_chord(event)
        && state.filter_ui.menu == Some(header_menus::HeaderMenu::ImageSearch)
    {
        tx.read_clipboard(|s: &mut DesktopState, content, _tx| {
            s.image_search_from_clipboard(content);
        });
        return true;
    }
    // Ctrl/Cmd+V with no text field focused imports pasted files, file paths, http(s) URLs or
    // a copied image.
    if !typing
        && is_paste_chord(event)
        && !state.settings_open
        && !state.command_palette_open
        && !state.pairing_modal_open
        && !state.smart_folder_editor_open
        && !state.filter_popover_open
    {
        tx.read_clipboard(|s: &mut DesktopState, content, _tx| {
            s.paste_import(content);
        });
        return true;
    }
    // Image editing keys (rotate, flip, crop, reset, note, colour picker, background); an open
    // crop owns Enter / Escape / the arrows.
    if !typing
        && state.viewer_open
        && state.dialog.is_none()
        && !state.settings_open
        && !state.command_palette_open
        && !state.pairing_modal_open
        && !state.smart_folder_editor_open
        && !state.filter_popover_open
        && viewer::edit::handle_key(state, event, tx)
    {
        return true;
    }
    // Actions: the panel shortcut, and every saved action's own shortcut. While the panel is
    // open, keys that would reach the grid behind it (Delete, letters) are swallowed.
    if !typing
        && !state.command_palette_open
        && !state.settings_open
        && !state.filter_popover_open
        && !state.smart_folder_editor_open
        && !state.pairing_modal_open
    {
        if state.matches_shortcut(crate::state::ShortcutAction::OpenActions, event) {
            actions_ui::toggle_actions_panel(state);
            return true;
        }
        if !state.actions.open && actions_ui::run_shortcut_key(state, event) {
            return true;
        }
    }
    // VLC-style video shortcuts when the lightbox viewer is open and no modal or text field owns focus.
    if !typing
        && state.viewer_open
        && state.dialog.is_none()
        && !state.settings_open
        && !state.command_palette_open
        && !state.pairing_modal_open
        && !state.smart_folder_editor_open
        && !state.filter_popover_open
        && viewer::handle_viewer_key(state, event, tx)
    {
        return true;
    }
    if !typing
        && state.any_viewer_open()
        && !state.modal_overlay_open()
        && state.matches_shortcut(crate::state::ShortcutAction::ToggleLoupe, event)
    {
        if tx.key_repeat() {
            return true;
        }
        tx.instant();
    }
    if !typing
        && !state.viewer_open
        && !state.modal_overlay_open()
        && state.dialog.is_none()
        && !state.sidebar_collapsed
        && sidebar::handle_tree_key(state, event, tx)
    {
        return true;
    }
    let was_fs = state.viewer_fullscreen;
    let was_editing_name = state.inspector_editing_name;
    let was_viewer_open = state.viewer_open;
    let handled = global_shortcut_with_focus(state, event, typing);
    if !was_editing_name && state.inspector_editing_name {
        let name = state.inspector_name_input.clone();
        state.inspector_name_edit.replace_text(name);
        tx.focus_when_shown("inspector-name-edit", false);
    }
    let is_fullscreen_key = !typing
        && (matches!(&event.key, Key::Function(11))
            || state.matches_shortcut(crate::state::ShortcutAction::ToggleFullscreen, event));
    if is_fullscreen_key
        || state.viewer_fullscreen != was_fs
        || (was_viewer_open && !state.viewer_open)
        || (matches!(&event.key, Key::Escape) && !state.viewer_fullscreen)
    {
        window_pin::set_full_screen(tx, state.viewer_fullscreen);
    }
    if was_viewer_open && !state.viewer_open && !state.any_viewer_open() {
        viewer::stop_video_player();
        viewer::edit::clear_grayscale_cache();
        viewer::clear_font_preview_cache();
        state.reset_viewer_model3d_state();
    }
    handled
}

/// Keys of every text field in the app (checked against the sources by a test): while one of
/// them has focus, window chords it does not consume itself must not fire.
const TEXT_FIELD_KEYS: &[&str] = &[
    "actions-name",
    "actions-search",
    "assistant-input-field",
    "assistant-rename-input",
    "dialog-input",
    "rename-find",
    "rename-replace",
    "rename-prefix",
    "rename-suffix",
    "rename-start",
    "watch-target-search",
    "watch-tags",
    "folder-description-input",
    "folder-lock-input",
    "header-search-input",
    "settings-plugin-source-url-input",
    "settings-plugin-store-search",
    "settings-plugin-url-input",
    "inspector-name-edit",
    "inspector-note-input",
    "inspector-tag-input",
    "inspector-url-input",
    "lock-password-input",
    "multi-folder-input",
    "multi-note-input",
    "multi-tag-input",
    "multi-url-input",
    "pairing-url-input",
    "palette-input",
    quick_switcher::INPUT_KEY,
    "selection-island-tag-input",
    "set-accent-hex",
    "set-ai-env",
    "set-ai-key",
    "set-ai-models",
    "set-ai-name",
    "set-ai-task-filter",
    "set-ai-url",
    "set-bg-hex",
    "set-funscript-app-id",
    "set-funscript-key",
    "set-funscript-latency",
    "set-funscript-url",
    "set-lock-confirm",
    "set-lock-current",
    "set-lock-new",
    "set-surface-hex",
    "settings-filter-input",
    "sf-add-tag-input",
    "sf-exc-tag-input",
    "sf-exif-aperture-max",
    "sf-exif-aperture-min",
    "sf-exif-camera-input",
    "sf-exif-focal-max",
    "sf-exif-focal-min",
    "sf-exif-iso-max",
    "sf-exif-iso-min",
    "sf-exif-lens-input",
    "sf-exif-shutter-max",
    "sf-exif-shutter-min",
    "sf-ext-input",
    "sf-note-input",
    "sf-query-input",
    "sf-url-input",
    "sidebar-folder-filter-input",
    "smart-folder-name",
    "tagger-folder-char",
    "tagger-folder-key",
    "tagger-folder-search",
    "tagger-install-input",
    "tagger-label-search",
    "tagger-limit-input",
    "tagger-malform-tag-input",
    "tagger-scope-input",
    "tagger-token-input",
    "viewer-font-sample-input",
];

/// `Ctrl/Cmd+F` without Shift or Alt focuses the toolbar search (`Ctrl+K` stays the palette).
fn is_focus_search_chord(event: &KeyEvent) -> bool {
    event.is_command('f') && !event.mods.shift && !event.mods.alt
}

/// `Ctrl/Cmd+V` without Shift or Alt.
fn is_paste_chord(event: &KeyEvent) -> bool {
    event.is_command('v') && !event.mods.shift && !event.mods.alt
}

pub(crate) fn is_text_field_key(key: &str) -> bool {
    TEXT_FIELD_KEYS.contains(&key)
        || filter_ui::FIELD_KEYS.contains(&key)
        // The Actions editor's per-step fields are keyed by their step index.
        || key.starts_with("actions-step-field-")
        || key.starts_with("actions-step-folder-input-")
}

/// Whether `event` is the primary modifier (Cmd / Ctrl) + `c`, with or without Shift.
/// `Ctrl+Q` / `Cmd+Q` without Shift or Alt.
fn is_quit_shortcut(event: &KeyEvent) -> bool {
    event.is_command('q') && !event.mods.shift && !event.mods.alt
}

fn is_primary_char(event: &KeyEvent, c: char) -> bool {
    event.is_command(c) || is_command_shift(event, c)
}

/// Whether `event` is the primary modifier (Cmd / Ctrl) + Shift + `c`, whether the platform
/// reports it as a command key or as text typed with those modifiers held.
fn is_command_shift(event: &KeyEvent, c: char) -> bool {
    let primary = event.mods.cmd || event.mods.ctrl;
    primary
        && event.mods.shift
        && !event.mods.alt
        && (event.is_command(c)
            || matches!(&event.key, Key::Text(t) if t.len() == 1 && t.eq_ignore_ascii_case(c.encode_utf8(&mut [0; 4]))))
}

fn global_shortcut(state: &mut DesktopState, event: &KeyEvent) -> bool {
    global_shortcut_with_focus(state, event, false)
}

/// `typing` is `true` while one of the app's text fields has focus: it keeps Ctrl/Cmd+Z, Y and
/// Shift+Z for its own text undo, so they never reach library undo / redo from there.
fn global_shortcut_with_focus(state: &mut DesktopState, event: &KeyEvent, typing: bool) -> bool {
    if state.dialog.is_some() {
        if matches!(&event.key, Key::Escape) {
            state.close_dialog();
            return true;
        }
        return false;
    }
    // Undo / Redo of desktop edits (not while any text field is being typed in, and not behind
    // an overlay: the edit would change something the user cannot see).
    if !state.inspector_editing_name && !typing && !state.modal_overlay_open() {
        if is_primary_char(event, 'z') && !event.mods.alt {
            if event.mods.shift {
                state.redo_last_edit();
            } else {
                state.undo_last_edit();
            }
            return true;
        }
        if is_primary_char(event, 'y') && !event.mods.shift && !event.mods.alt {
            state.redo_last_edit();
            return true;
        }
    }
    if is_command_shift(event, 'e') && !state.viewer_open && !state.modal_overlay_open() {
        if state.selection_count() == 0 {
            state.status_toast = Some("Select items to export".to_string());
        } else {
            state.open_dialog(dialogs::Dialog::Export);
        }
        return true;
    }
    if state.matches_shortcut(crate::state::ShortcutAction::OpenSettings, event) {
        if state.settings_open {
            state.close_settings();
        } else {
            state.open_settings(crate::state::SettingsTab::General);
        }
        return true;
    }
    // Pair Mobile stacks over Settings when opened from Settings → MCP & Mobile Sync, so Esc
    // dismisses ONLY the Pair modal first; a second Esc closes Settings underneath.
    if state.pairing_modal_open {
        if matches!(&event.key, Key::Escape) {
            state.close_pairing_modal();
            return true;
        }
        return false;
    }
    if state.settings_open {
        if matches!(&event.key, Key::Escape) {
            if state.settings_language_open {
                state.settings_language_open = false;
            } else {
                state.close_settings();
            }
            return true;
        }
        return false;
    }
    // A plain-key rebinding must not fire while a text field has focus (chords still do).
    if (!typing || event.mods.cmd || event.mods.ctrl || event.mods.alt)
        && state.matches_shortcut(crate::state::ShortcutAction::QuickSwitcher, event)
    {
        state.toggle_quick_switcher();
        return true;
    }
    if state.matches_shortcut(crate::state::ShortcutAction::CommandPalette, event) {
        state.command_palette_open = !state.command_palette_open;
        if state.command_palette_open {
            state.quick_switcher.open = false;
            state.filter_popover_open = false;
            state.pairing_modal_open = false;
            state.smart_folder_editor_open = false;
            state.smart_folder_clear_confirm = false;
        }
        return true;
    }
    if is_command_shift(event, 'd') {
        state.open_duplicates_view();
        return true;
    }
    if state.matches_shortcut(crate::state::ShortcutAction::ToggleFilterBar, event) {
        state.filter_bar_open = !state.filter_bar_open;
        return true;
    }
    if !typing
        && !state.viewer_open
        && !state.modal_overlay_open()
        && state.active_view == ActiveView::Board
        && board::handle_board_key(state, event)
    {
        return true;
    }
    if !typing && !state.viewer_open {
        // Ctrl+Plus is Ctrl+Shift+= on most keyboards: the default chord answers to both.
        let plus = event.is_command('+')
            && !event.mods.alt
            && state.shortcut_for(crate::state::ShortcutAction::GridMoreColumns)
                == crate::state::ShortcutAction::GridMoreColumns.default_chord();
        if plus || state.matches_shortcut(crate::state::ShortcutAction::GridMoreColumns, event) {
            header::zoom_columns(state, true);
            return true;
        }
        if state.matches_shortcut(crate::state::ShortcutAction::GridFewerColumns, event) {
            header::zoom_columns(state, false);
            return true;
        }
    }
    if event.is_command('a') && !state.store.is_empty() {
        // Straight from the id snapshot: no chunk has to be hydrated.
        state.select_all_items();
        return true;
    }
    // User-customizable actions (evaluated before the plain-key modifier gate so bindings with
    // Ctrl/Alt/Shift modifiers work anywhere, while unmodified bindings respect `typing`).
    let has_mods = event.mods.cmd || event.mods.ctrl || event.mods.alt;
    if !typing || has_mods {
        use crate::state::ShortcutAction as SA;
        if state.matches_shortcut(SA::OpenViewer, event) {
            if state.viewer_open {
                if viewer::toggle_active_video_playback(state) {
                    return true;
                }
                state.viewer_open = false;
                state.viewer_fullscreen = false;
                state.viewer_chrome_hidden = false;
                state.viewer_slideshow = false;
                state.viewer_edit.eyedropper = false;
                state.viewer_edit.menu = None;
                if !state.any_viewer_open() {
                    viewer::stop_video_player();
                    viewer::edit::clear_grayscale_cache();
                    viewer::clear_font_preview_cache();
                    state.reset_viewer_model3d_state();
                }
                return true;
            } else if state.selected_item.is_some() || !state.store.is_empty() {
                if state.selected_item.is_none()
                    && let Some(first) = state.store.first_id()
                {
                    state.select_single(first);
                }
                state.viewer_open = true;
                state.viewer_zoom = 1.0;
                state.viewer_pan = (0.0, 0.0);
                state.prefetch_viewer_neighbors();
                return true;
            }
            return false;
        }
        if !state.viewer_open && state.matches_shortcut(SA::ToggleViewerPane, event) {
            state.viewer_pane_open = !state.viewer_pane_open;
            if state.viewer_pane_open {
                if state.selected_item.is_none()
                    && let Some(first) = state.store.first_id()
                {
                    state.select_single(first);
                }
                state.prefetch_viewer_neighbors();
            } else if !state.any_viewer_open() {
                viewer::stop_video_player();
                viewer::edit::clear_grayscale_cache();
                viewer::clear_font_preview_cache();
                state.reset_viewer_model3d_state();
            }
            return true;
        }
        if !state.viewer_open && state.matches_shortcut(SA::ToggleAssistant, event) {
            state.toggle_assistant();
            return true;
        }
        if state.matches_shortcut(SA::ToggleFullscreen, event) {
            if !state.viewer_open && state.selected_item.is_some() {
                state.viewer_open = true;
            }
            let next = !state.viewer_fullscreen;
            state.viewer_fullscreen = next;
            if state.viewer_open {
                state.viewer_chrome_hidden = next;
            }
            return true;
        }
        if state.matches_shortcut(SA::ToggleInspector, event) {
            if state.viewer_open {
                state.viewer_inspector_open = !state.viewer_inspector_open;
            } else {
                state.toggle_inspector();
                if !state.inspector_open {
                    inspector::stop_inspector_video_player();
                }
            }
            return true;
        }
        if state.matches_shortcut(SA::ToggleFavorite, event) {
            if let Some(id) = state.selected_item {
                let next_fav = !state
                    .selected_item_detail
                    .as_ref()
                    .is_some_and(|d| d.favourite);
                state.apply_item_favourite(id, next_fav);
                return true;
            }
            return false;
        }
        if state.matches_shortcut(SA::RotateImage, event) {
            if state.viewer_open {
                return state.edit_rotate_cw();
            }
            let candidates: Vec<FolderId> = state
                .folders
                .iter()
                .filter(|f| f.item_count > 0 && Some(f.id) != state.active_folder)
                .map(|f| f.id)
                .collect();
            if !candidates.is_empty() {
                let seed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos() as usize);
                let fid = candidates[seed % candidates.len()];
                state.open_folder_generic(fid);
                return true;
            }
            return false;
        }
        if state.viewer_open && state.matches_shortcut(SA::FlipHorizontal, event) {
            return state.edit_flip_horizontal();
        }
        if state.viewer_open && state.matches_shortcut(SA::ToggleSlideshow, event) {
            state.viewer_slideshow = !state.viewer_slideshow;
            if state.viewer_slideshow && state.viewer_slideshow_auto_hide {
                state.viewer_chrome_hidden = true;
            }
            state.status_toast = Some(if state.viewer_slideshow {
                format!(
                    "Slideshow started ({:.0}s)",
                    state.viewer_slideshow_interval_s
                )
            } else {
                "Slideshow paused".to_string()
            });
            return true;
        }
        // Any open viewer (lightbox, docked pane, detached window) takes `Z`.
        if state.any_viewer_open() && state.matches_shortcut(SA::ToggleLoupe, event) {
            return viewer::toggle_loupe(state);
        }
        if !state.viewer_open && state.matches_shortcut(SA::QuickMove, event) {
            state.open_quick_move();
            return true;
        }
        if !state.viewer_open && state.matches_shortcut(SA::ToggleCaptions, event) {
            state.show_captions = !state.show_captions;
            return true;
        }
        if state.matches_shortcut(SA::ToggleTheme, event) {
            state.toggle_theme();
            return true;
        }
        if state.matches_shortcut(SA::WindowOpacityUp, event) {
            state.step_window_opacity(crate::window_pin::OPACITY_STEP);
            return true;
        }
        if state.matches_shortcut(SA::WindowOpacityDown, event) {
            state.step_window_opacity(-crate::window_pin::OPACITY_STEP);
            return true;
        }
        if state.matches_shortcut(SA::ToggleClickThrough, event) {
            let next = !state.click_through;
            state.set_click_through(next);
            return true;
        }
    }
    // Alt+Left / Alt+Right: history, as in a browser or file manager.
    if event.mods.alt && !event.mods.cmd && !event.mods.ctrl && !state.viewer_open {
        match &event.key {
            Key::Left => {
                header::navigate_back(state);
                return true;
            }
            Key::Right => {
                header::navigate_forward(state);
                return true;
            }
            _ => {}
        }
    }
    if event.mods.cmd || event.mods.ctrl || event.mods.alt {
        return false;
    }
    match &event.key {
        Key::Function(11) => {
            if !state.viewer_open && state.selected_item.is_some() {
                state.viewer_open = true;
            }
            let next = !state.viewer_fullscreen;
            state.viewer_fullscreen = next;
            if state.viewer_open {
                state.viewer_chrome_hidden = next;
            }
            true
        }
        Key::Function(2) if !typing && state.selection_count() > 1 => {
            state.open_batch_rename();
            true
        }
        Key::Function(2) if !typing => {
            if state.selected_item.is_some() {
                state.inspector_open = true;
                state.inspector_editing_name = !state.inspector_editing_name;
                return true;
            }
            false
        }
        Key::Escape => {
            if state.viewer_open && state.viewer_edit.menu.is_some() {
                state.viewer_edit.menu = None;
                true
            } else if state.viewer_open && state.viewer_slideshow_menu_open {
                state.viewer_slideshow_menu_open = false;
                true
            } else if state.viewer_open && state.active_crop().is_some() {
                state.crop_cancel();
                true
            } else if state.viewer_open && state.cancel_comment_drawing() {
                true
            } else if state.viewer_open && state.viewer_edit.eyedropper {
                state.exit_eyedropper();
                true
            } else if state.viewer_open && state.viewer_loupe_active {
                state.viewer_loupe_active = false;
                state.save_prefs();
                true
            } else if state.viewer_fullscreen {
                state.viewer_fullscreen = false;
                state.viewer_chrome_hidden = false;
                true
            } else if state.viewer_open {
                state.viewer_open = false;
                state.viewer_chrome_hidden = false;
                state.viewer_slideshow = false;
                state.viewer_compare_item = None;
                state.viewer_loupe_active = false;
                state.viewer_edit.eyedropper = false;
                state.viewer_edit.menu = None;
                if !state.any_viewer_open() {
                    viewer::stop_video_player();
                    viewer::edit::clear_grayscale_cache();
                    viewer::clear_font_preview_cache();
                    state.reset_viewer_model3d_state();
                }
                true
            } else if state.island_tag_popover_open {
                state.island_tag_popover_open = false;
                true
            } else if state.crumb_popover_open {
                state.crumb_popover_open = false;
                true
            } else if state.search_autocomplete_open {
                state.search_autocomplete_open = false;
                true
            } else if state.filter_ui.menu.is_some() {
                state.close_header_menu();
                true
            } else if state.smart_folder_editor_open {
                state.smart_folder_editor_open = false;
                state.smart_folder_editing_id = None;
                state.smart_folder_clear_confirm = false;
                true
            } else if state.command_palette_open {
                state.command_palette_open = false;
                true
            } else if state.filter_popover_open {
                state.filter_popover_open = false;
                true
            } else if state.viewer_loupe_active {
                state.viewer_loupe_active = false;
                state.save_prefs();
                true
            } else if state.active_view == ActiveView::Board {
                if state.cancel_active_board_drag() || state.cancel_board_crop() {
                    true
                } else if state.board.has_open_popover() {
                    state.board.close_popovers();
                    true
                } else if state.board.has_selection() {
                    state.board.clear_selection();
                    true
                } else {
                    false
                }
            } else if state.selected_item.is_some() || !state.multi_selection.is_empty() {
                state.clear_selection();
                true
            } else if header::filters_active(state) {
                state.clear_all_filters();
                state.status_toast = Some("Cleared all filters".to_string());
                true
            } else {
                false
            }
        }
        Key::Enter if !state.viewer_open && !state.command_palette_open => {
            if state.selected_item.is_some() {
                state.viewer_open = true;
                state.viewer_zoom = 1.0;
                state.viewer_pan = (0.0, 0.0);
                state.prefetch_viewer_neighbors();
                true
            } else {
                false
            }
        }
        Key::Text(t)
            if t.eq_ignore_ascii_case("z")
                && event.mods.shift
                && !typing
                && state.any_viewer_open() =>
        {
            state.prefs.viewer_loupe_square = !state.prefs.viewer_loupe_square;
            state.save_prefs();
            state.status_toast = Some(if state.prefs.viewer_loupe_square {
                "Loupe shape: Squircle".to_string()
            } else {
                "Loupe shape: Circle".to_string()
            });
            true
        }
        Key::Tab if state.viewer_open => {
            viewer::toggle_viewer_overlay(state);
            true
        }
        Key::Right if state.viewer_open && event.mods.shift && viewer::active_is_video(state) => {
            viewer::seek_active_video_by(state, 5_000)
        }
        Key::Left if state.viewer_open && event.mods.shift && viewer::active_is_video(state) => {
            viewer::seek_active_video_by(state, -5_000)
        }
        Key::Text(t) if state.viewer_open && t == "." && viewer::active_is_video(state) => {
            viewer::step_active_video_frame(state, 1)
        }
        Key::Text(t) if state.viewer_open && t == "," && viewer::active_is_video(state) => {
            viewer::step_active_video_frame(state, -1)
        }
        Key::Text(t)
            if state.viewer_open
                && t.eq_ignore_ascii_case("m")
                && viewer::active_is_video(state) =>
        {
            viewer::toggle_active_video_mute(state)
        }
        Key::Right | Key::Down => {
            state.select_next_item();
            true
        }
        Key::Left | Key::Up => {
            state.select_prev_item();
            true
        }
        Key::Text(t) if t.eq_ignore_ascii_case("j") => {
            if state.viewer_open && viewer::active_is_video(state) {
                return viewer::seek_active_video_by(state, -10_000);
            }
            state.select_next_item();
            true
        }
        Key::Text(t) if t.eq_ignore_ascii_case("k") => {
            if state.viewer_open && viewer::active_is_video(state) {
                return viewer::toggle_active_video_playback(state);
            }
            state.select_prev_item();
            true
        }
        Key::Text(t) if (t == "+" || t == "=") && state.viewer_open => {
            state.viewer_zoom = viewer::zoom_in(state.viewer_zoom);
            true
        }
        Key::Text(t) if t == "-" && state.viewer_open => {
            state.viewer_zoom = viewer::zoom_out(state.viewer_zoom);
            true
        }
        Key::Text(t) if t == "]" => {
            // `open_folder_generic` updates the view, history, sidebar, folder bar and query.
            state.next_set();
            true
        }
        Key::Text(t) if t == "[" => {
            // `open_folder_generic` updates the view, history, sidebar, folder bar and query.
            state.prev_set();
            true
        }
        Key::Text(t) if t == "}" => {
            // `open_folder_generic` updates the view, history, sidebar, folder bar and query.
            state.next_creator();
            true
        }
        Key::Text(t) if t == "{" => {
            // `open_folder_generic` updates the view, history, sidebar, folder bar and query.
            state.prev_creator();
            true
        }
        Key::Home if !state.viewer_open => {
            state.scroll_to_start();
            true
        }
        Key::End if !state.viewer_open => {
            state.scroll_to_end();
            true
        }
        Key::PageUp if !state.viewer_open => {
            state.scroll_by_pages(-1);
            true
        }
        Key::PageDown if !state.viewer_open => {
            state.scroll_by_pages(1);
            true
        }
        Key::Text(t) if !typing && t == "?" => {
            state.open_dialog(dialogs::Dialog::Shortcuts);
            true
        }
        Key::Text(t) if !typing && t.len() == 1 && t.bytes().all(|b| b.is_ascii_digit()) => {
            let digit = t.as_bytes()[0] - b'0';
            if digit <= 5 {
                if state.viewer_open && digit == 0 && !viewer::active_is_video(state) {
                    state.viewer_zoom = viewer::zoom_fit();
                    state.viewer_pan = (0.0, 0.0);
                    return true;
                }
                if let Some(id) = state.selected_item {
                    // A read-only or failed write replaces this with its own error.
                    state.status_toast = Some(if digit == 0 {
                        "Cleared rating".to_string()
                    } else {
                        format!("Rated {digit} ★")
                    });
                    state.apply_item_rating(id, digit);
                    return true;
                }
            }
            false
        }
        Key::Delete => {
            let ids = state.selection_ids();
            if ids.is_empty() {
                false
            } else if state.trash_view {
                // Already in the Trash: Delete never destroys anything (Empty Trash does).
                state.status_toast =
                    Some("Use Restore, or Empty Trash to delete permanently".to_string());
                true
            } else {
                // One transaction and one snapshot rebuild however many items are selected.
                if state.apply_items_trash(&ids) {
                    state.status_toast = Some(if ids.len() == 1 {
                        "Moved to Suzaku Trash (source file untouched)".to_string()
                    } else {
                        format!(
                            "Moved {} items to Suzaku Trash (source files untouched)",
                            ids.len()
                        )
                    });
                }
                true
            }
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Deterministic, generic demo fixture (D38: no third-party media)
// ---------------------------------------------------------------------------

/// One demo folder: id, parent, name, item count, unseen items, pinned.
struct DemoFolder {
    id: u32,
    parent: Option<u32>,
    name: &'static str,
    item_count: u32,
    unseen: u32,
    pinned: bool,
}

const fn demo_folder_row(
    id: u32,
    parent: Option<u32>,
    name: &'static str,
    item_count: u32,
    unseen: u32,
    pinned: bool,
) -> DemoFolder {
    DemoFolder {
        id,
        parent,
        name,
        item_count,
        unseen,
        pinned,
    }
}

/// A small generic library: nested folders of photography, architecture, motion, UI design
/// and reference material, at mixed depths.
const DEMO_FOLDERS: [DemoFolder; 24] = [
    demo_folder_row(1, None, "Photography", 9_412, 0, true),
    demo_folder_row(2, None, "Architecture", 3_108, 0, false),
    demo_folder_row(3, None, "Motion", 846, 0, false),
    demo_folder_row(4, None, "UI Design", 5_930, 0, true),
    demo_folder_row(5, None, "References", 2_204, 0, false),
    demo_folder_row(10, Some(1), "Travel", 2_316, 0, false),
    demo_folder_row(11, Some(1), "Portraits", 1_874, 12, false),
    demo_folder_row(12, Some(1), "Landscapes", 3_051, 0, false),
    demo_folder_row(13, Some(1), "Macro", 712, 4, false),
    demo_folder_row(14, Some(1), "Street", 1_459, 0, false),
    demo_folder_row(100, Some(10), "Kyoto 2025", DEMO_SET_ITEMS, 6, false),
    demo_folder_row(101, Some(10), "Iceland Ring Road", 388, 0, false),
    demo_folder_row(102, Some(10), "Lisbon Streets", 214, 9, false),
    demo_folder_row(103, Some(10), "Patagonia", 530, 0, false),
    demo_folder_row(20, Some(2), "Brutalism", 942, 0, false),
    demo_folder_row(21, Some(2), "Interiors", 1_377, 3, false),
    demo_folder_row(22, Some(2), "Bridges", 410, 0, false),
    demo_folder_row(30, Some(3), "Product Reels", 318, 2, false),
    demo_folder_row(31, Some(3), "Screen Recordings", 528, 0, false),
    demo_folder_row(40, Some(4), "Dashboards", 2_206, 0, false),
    demo_folder_row(41, Some(4), "Mobile Screens", 2_811, 18, false),
    demo_folder_row(42, Some(4), "Icon Sets", 913, 0, false),
    demo_folder_row(50, Some(5), "Color Studies", 1_120, 0, false),
    demo_folder_row(51, Some(5), "Typography", 1_084, 0, false),
];

/// Subjects the demo item names cycle through.
const DEMO_SUBJECTS: [&str; 8] = [
    "temple-gate",
    "night-market",
    "bamboo-path",
    "river-walk",
    "tea-house",
    "train-platform",
    "lantern-row",
    "garden-pond",
];

/// A complete, deterministic folder scene for interactive use without a library and for the
/// headless snapshots. `SetDetail` opens `Photography › Travel › Kyoto 2025` (48 mixed items,
/// item 15 selected); `SetsGrid` shows `Photography`'s subfolders; `AllItems` the whole library.
/// No item or folder has a media file, so the fixture ships no third-party images.
pub fn demo_state(dark: bool, active_view: ActiveView) -> DesktopState {
    let active_folder = match active_view {
        ActiveView::SetsGrid => Some(DEMO_PARENT_FOLDER),
        ActiveView::SetDetail => Some(DEMO_SET),
        ActiveView::AllItems | ActiveView::Duplicates | ActiveView::Board => None,
    };
    let inspector_open = active_view != ActiveView::SetsGrid;
    let columns = if inspector_open { 4 } else { 5 };

    let mut state = DesktopState {
        dark,
        active_view,
        active_folder,
        folders: demo_folders(),
        sidebar_expanded: demo_expanded_folders(active_view),
        sidebar_jump: String::new(),
        store: item_store::ItemStore::from_items((1..=DEMO_SET_ITEMS).map(demo_summary).collect()),
        grid_columns: 4,
        layout_mode: LayoutMode::Justified,
        viewport: grid::GridViewport {
            total_items: DEMO_SET_ITEMS,
            columns,
            row_height: 220.0,
            viewport_height: 820.0,
            first_row: 0,
            sub_row_offset: 0.0,
        },
        inspector_open,
        assistant_messages: demo_assistant_messages(),
        total_items: DEMO_LIBRARY_ITEMS,
        recent_count: 214,
        unsorted_count: 1_093,
        favourites_count: 386,
        tagging_status: Some("Tagging · 1.2k left".to_string()),
        library_name: APP_NAME.to_string(),
        folder_meta: demo_folder_meta(),
        tag_catalog: demo_tag_catalog(),
        ..DesktopState::default()
    };

    if active_view == ActiveView::SetsGrid {
        // The fixture's Portraits and Macro memberships are disjoint.
        state.scope_summary = Some(state::ScopeSummary {
            folder: DEMO_PARENT_FOLDER,
            items: DEMO_FOLDERS[0].item_count,
            unseen: 16,
            latest: None,
        });
    } else {
        let selected = ItemId(DEMO_SELECTED_ITEM);
        state.selected_item = Some(selected);
        state.multi_selection.insert(selected);
        state.selected_item_detail = Some(demo_detail_item());
        state.inspector_extra = Some(demo_inspector_extra());
    }
    state
}

fn demo_folders() -> Vec<Folder> {
    DEMO_FOLDERS
        .iter()
        .enumerate()
        .map(|(index, row)| Folder {
            id: FolderId(row.id),
            eagle_id: None,
            parent_id: row.parent.map(FolderId),
            name: row.name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: DEMO_NOW_MS - index as i64 * 86_400_000,
            sort_order: index as i32,
            cover_item_id: None,
            pinned: row.pinned,
            unseen_count: row.unseen,
            item_count: row.item_count,
            eagle_extra_json: None,
        })
        .collect()
}

/// `Photography` is expanded to its subfolders; the folder scene also expands `Travel`.
fn demo_expanded_folders(active_view: ActiveView) -> HashSet<FolderId> {
    let mut expanded: HashSet<FolderId> = [FolderId(1)].into_iter().collect();
    if active_view == ActiveView::SetDetail {
        expanded.insert(FolderId(10));
    }
    expanded
}

/// Child and item counts for every folder; no cover images.
fn demo_folder_meta() -> HashMap<FolderId, FolderDisplayMeta> {
    DEMO_FOLDERS
        .iter()
        .map(|row| {
            let children = DEMO_FOLDERS
                .iter()
                .filter(|child| child.parent == Some(row.id))
                .count() as u32;
            (
                FolderId(row.id),
                FolderDisplayMeta {
                    set_count: children,
                    child_count: children,
                    direct_item_count: if children == 0 { row.item_count } else { 0 },
                    recursive_item_count: row.item_count,
                    has_direct_items: children == 0,
                    has_children: children > 0,
                    video_count: if row.id == DEMO_SET.0 { 6 } else { 0 },
                    ..FolderDisplayMeta::default()
                },
            )
        })
        .collect()
}

fn demo_tag_catalog() -> HashMap<TagId, TagDisplayInfo> {
    let mut catalog = HashMap::new();
    let mut add = |id: u32, name: &str, group: &str| {
        catalog.insert(
            TagId(id),
            TagDisplayInfo {
                name: name.to_string(),
                group: group.to_string(),
            },
        );
    };
    add(1, "temple", "Subject");
    add(2, "gate", "Subject");
    add(3, "wood", "Material");
    add(4, "vermilion", "Color");
    add(5, "dusk", "Light");
    add(6, "long exposure", "Technique");
    add(7, "kyoto", "Place");
    add(11, "lantern", "Subject");
    add(12, "symmetry", "Composition");
    catalog
}

/// Six proportional palette swatches (warm vermilion, stone, dusk blue, ...).
fn demo_palette_swatches() -> Vec<ColorSwatch> {
    const SWATCHES: [(u8, u8, u8, f32); 6] = [
        (196, 72, 48, 0.30),
        (214, 206, 194, 0.24),
        (52, 66, 98, 0.18),
        (232, 176, 120, 0.12),
        (70, 58, 52, 0.10),
        (22, 22, 28, 0.06),
    ];
    SWATCHES
        .iter()
        .enumerate()
        .map(|(index, &(r, g, b, ratio))| ColorSwatch {
            r,
            g,
            b,
            ratio,
            oklab_bin: index as u8,
        })
        .collect()
}

/// The demo item's kind, extension and pixel size: a deterministic mix of portrait, landscape,
/// square and panorama stills, a few short videos and animated GIFs.
fn demo_media(index: u32) -> (MediaKind, &'static str, u32, u32, Option<u64>) {
    match index {
        6 | 19 | 33 | 41 => (
            MediaKind::Video,
            "mp4",
            1920,
            1080,
            Some(12_000 + u64::from(index) * 900),
        ),
        11 | 27 => (
            MediaKind::Video,
            "mov",
            1080,
            1920,
            Some(8_000 + u64::from(index) * 500),
        ),
        9 | 24 | 38 => (MediaKind::AnimatedImage, "gif", 800, 800, None),
        _ => match index % 5 {
            0 => (MediaKind::Image, "jpg", 4000, 6000, None),
            1 => (MediaKind::Image, "jpg", 6000, 4000, None),
            2 => (MediaKind::Image, "png", 2400, 2400, None),
            3 => (MediaKind::Image, "webp", 3600, 2400, None),
            _ => (MediaKind::Image, "jpg", 7200, 2400, None),
        },
    }
}

fn demo_item_name(index: u32) -> String {
    let subject = DEMO_SUBJECTS[(index as usize) % DEMO_SUBJECTS.len()];
    format!("kyoto_{subject}_{index:03}")
}

fn demo_summary(index: u32) -> ItemSummary {
    let (kind, ext, width, height, duration_ms) = demo_media(index);
    ItemSummary {
        id: ItemId(index),
        name: demo_item_name(index),
        ext: ext.to_string(),
        kind,
        size_bytes: 2_400_000 + u64::from(index) * 97_000,
        width,
        height,
        duration_ms,
        created_at_ms: DEMO_NOW_MS - i64::from(index) * 86_400_000,
        rating: (index % 6) as u8,
        content_rating: ContentRating::Safe,
        favourite: index == DEMO_SELECTED_ITEM || index.is_multiple_of(9),
        seen: index % 8 != 3,
        folders: vec![DEMO_SET],
        thumbhash: None,
        palettes: demo_palette_swatches(),
    }
}

/// The selected inspector item: a 6000 × 4000 landscape still of 15.6 MB.
fn demo_detail_item() -> Item {
    let summary = demo_summary(DEMO_SELECTED_ITEM);
    Item {
        id: ItemId(DEMO_SELECTED_ITEM),
        eagle_id: EagleId("DEMOITEM00015".to_string()),
        name: summary.name.clone(),
        ext: summary.ext.clone(),
        kind: summary.kind,
        size_bytes: 16_357_786,
        width: summary.width,
        height: summary.height,
        duration_ms: None,
        created_at_ms: summary.created_at_ms,
        modified_at_ms: summary.created_at_ms,
        rating: 4,
        content_rating: ContentRating::Safe,
        favourite: true,
        seen: true,
        trashed_at_ms: None,
        url: None,
        annotation: Some("Blue hour at the temple gate.".to_string()),
        blake3_hash: None,
        phash: None,
        thumbhash: None,
        folders: vec![DEMO_SET],
        tags: demo_tags(),
        palettes: demo_palette_swatches(),
        eagle_extra_json: None,
    }
}

/// Seven confirmed tags plus two AI suggestions with provenance.
fn demo_tags() -> Vec<TagAssignment> {
    let user = || Provenance {
        source: "user".to_string(),
        updated_at_ms: DEMO_NOW_MS,
        confidence_bps: None,
    };
    let ai = |confidence_bps: u16| Provenance {
        source: "wd3-v1".to_string(),
        updated_at_ms: DEMO_NOW_MS,
        confidence_bps: Some(confidence_bps),
    };
    let mut tags: Vec<TagAssignment> = [1, 2, 3, 4, 5, 6, 7]
        .into_iter()
        .map(|id| TagAssignment {
            tag_id: TagId(id),
            suggested: false,
            provenance: user(),
        })
        .collect();
    tags.push(TagAssignment {
        tag_id: TagId(11),
        suggested: true,
        provenance: ai(8_780),
    });
    tags.push(TagAssignment {
        tag_id: TagId(12),
        suggested: true,
        provenance: ai(7_100),
    });
    tags
}

fn demo_inspector_extra() -> InspectorExtraMeta {
    InspectorExtraMeta {
        parent_folder: Some(("Travel".to_string(), DEMO_SET_ITEMS)),
        character: None,
        series: None,
        folder_name: Some(("Kyoto 2025".to_string(), DEMO_SET_ITEMS)),
        date_label: Some("30 Nov 2026".to_string()),
        similar_paths: Vec::new(),
        similar_items: Vec::new(),
        similar_more_count: 12,
        total_tag_count: 9,
        other_tags_label: None,
        provenance_label: Some("wd3-v1 · 2 Dec 2026".to_string()),
        ..InspectorExtraMeta::default()
    }
}

fn demo_assistant_messages() -> Vec<AssistantMessage> {
    vec![
        AssistantMessage {
            role: "user".to_string(),
            content: "Tag the unseen shots in Kyoto 2025 and file them in the folder.".to_string(),
            proposal: None,
        },
        AssistantMessage {
            role: "assistant".to_string(),
            content: "I found two unseen shots that match the folder's palette. Applying this \
                      adopts both suggested tags, files one shot and marks one as seen."
                .to_string(),
            proposal: Some(demo_change_set()),
        },
    ]
}

fn demo_change_set() -> ChangeSet {
    ChangeSet {
        id: ChangeSetId(7),
        summary: "Tag unseen shots in Kyoto 2025".to_string(),
        actor: "assistant".to_string(),
        created_at_ms: DEMO_NOW_MS,
        state: ChangeSetState::Proposed,
        ops: vec![
            ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(2),
                tag_id: TagId(11),
            },
            ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(3),
                tag_id: TagId(12),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(6),
                folder_id: DEMO_SET,
            },
            ChangeOp::SetSeen {
                item_id: ItemId(4),
                seen: true,
            },
        ],
    }
}

/// Scene setup: `--snap --scene <name>` and the headless tests share these functions, so the
/// snapshots cover exactly the states the tests assert.
fn scene_sets(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetsGrid);
}

fn scene_set(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
}

/// `Photography` (five subfolders, items of its own) with the subfolder panel docked at `dock`.
fn scene_subfolder_dock(state: &mut DesktopState, dark: bool, dock: SubfolderDock) {
    *state = demo_state(dark, ActiveView::SetDetail);
    state.active_folder = Some(DEMO_PARENT_FOLDER);
    state.prefs.subfolder_dock = dock;
}

fn scene_sets_light(state: &mut DesktopState) {
    *state = demo_state(false, ActiveView::SetsGrid);
}

fn scene_set_light(state: &mut DesktopState) {
    *state = demo_state(false, ActiveView::SetDetail);
}

fn scene_assistant(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.assistant_open = true;
    state.inspector_open = false;
}

fn scene_assistant_llm(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.assistant_open = true;
    state.inspector_open = false;
    state.prefs.ai_models.providers = ai_demo_providers();
    state.prefs.ai_models.default_language = Some(crate::prefs_ext::ModelRef {
        provider: "openai".into(),
        model: "gpt-4o-mini".into(),
    });
    let msg = |role: &str, content: &str| crate::state::AssistantMessage {
        role: role.into(),
        content: content.into(),
        proposal: None,
    };
    state.assistant_messages = vec![
        msg(
            "user",
            "How many of these have no tags, and rate the selected ones 4 stars",
        ),
        msg("assistant", "Showing 1,204 items without any tag."),
        msg(
            "assistant",
            "Ready to apply: Rate 3 items 4★. It is waiting for your approval.",
        ),
    ];
    state.assistant_threads[0].id = "demo".into();
    state.demo_streaming_turn(
        "gpt-4o-mini",
        "Most of the untagged items are PNG screenshots from the last two weeks, so",
    );
}

fn scene_assistant_llm_error(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.assistant_open = true;
    state.inspector_open = false;
    state.prefs.ai_models.providers = ai_demo_providers();
    state.prefs.ai_models.default_language = Some(crate::prefs_ext::ModelRef {
        provider: "local-llamacpp".into(),
        model: "Qwen3VL-8B-Instruct-Q4_K_M".into(),
    });
    let msg = |role: &str, content: &str| crate::state::AssistantMessage {
        role: role.into(),
        content: content.into(),
        proposal: None,
    };
    state.assistant_messages = vec![
        msg("user", "summarize my library"),
        msg(
            "assistant",
            "⚠ OpenAI did not accept the API key. Check it in Settings → AI Models (Edit the provider and paste the key again). The provider said: Incorrect API key provided.",
        ),
        msg("user", "describe the selected image"),
        msg(
            "assistant",
            "To describe this image I would send a copy of it to api.openai.com (OpenAI). Nothing has been sent. Confirm below to send it.",
        ),
    ];
    state.ai_ui.caption_confirm = Some(crate::ai_vision::CaptionConfirm {
        item: phoenix_core::ItemId(1),
        source: crate::ai_vision::CaptionSource::Assistant,
        host: "api.openai.com".into(),
        provider: state.ai_provider("openai").unwrap().clone(),
        model: "gpt-4o".into(),
    });
}

fn scene_inspector_describe(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.inspector_open = true;
    state.prefs.ai_models.providers = ai_demo_providers();
    state.prefs.ai_models.default_vision = Some(crate::prefs_ext::ModelRef {
        provider: "openai".into(),
        model: "gpt-4o".into(),
    });
    if let Some(id) = (0..state.store.len())
        .filter_map(|i| state.store.get(i))
        .find(|it| crate::ai_vision::is_describable_ext(&it.ext))
        .map(|it| it.id)
    {
        state.select_single(id);
        state.inspector_extra = None;
        state.ai_rt.lock().captions.insert(
            id.0,
            Ok(crate::ai_vision::CaptionEntry {
                caption: "A cat in a maid outfit holding a tray, standing in a sunlit cafe.".into(),
                tags: vec!["cat".into(), "maid".into(), "cafe".into(), "tray".into()],
                by: "OpenAI · gpt-4o".into(),
            }),
        );
    }
}

fn scene_inspector_describe_confirm(state: &mut DesktopState) {
    scene_inspector_describe(state);
    if let Some(id) = state.selected_item {
        state.ai_rt.lock().captions.remove(&id.0);
        state.ai_ui.caption_confirm = Some(crate::ai_vision::CaptionConfirm {
            item: id,
            source: crate::ai_vision::CaptionSource::Inspector,
            host: "api.openai.com".into(),
            provider: state.ai_provider("openai").unwrap().clone(),
            model: "gpt-4o".into(),
        });
    }
}

fn scene_viewer(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.viewer_open = true;
}

fn scene_palette(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::AllItems);
    state.command_palette_open = true;
}

fn scene_settings_tab(dark: bool, tab: crate::state::SettingsTab) -> DesktopState {
    let mut state = demo_state(dark, ActiveView::SetDetail);
    state.open_settings(tab);
    if tab == crate::state::SettingsTab::Plugins {
        state.plugin_config_expanded = Some("suzaku.comfyui-inspector".to_string());
    }
    state
}

fn scene_settings_general(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::General);
}

/// The General tab with a library on a USB disk whose database sits in the library: the card
/// recommends keeping it local.
fn scene_settings_storage(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::General);
    let root = std::path::PathBuf::from("D:/Sample.library");
    state.storage_view_override = Some(crate::settings::StorageView {
        layout: phoenix_db::layout::Layout {
            db_path: root.join("suzaku/suzaku.db"),
            data_dir: root.join("suzaku"),
            cache_dir: std::path::PathBuf::from("C:/Users/me/AppData/Local/Suzaku/cache"),
            library_root: Some(root),
            portable: true,
            db_in_library: true,
        },
        drive: Some(phoenix_db::layout::DriveInfo {
            kind: phoenix_db::layout::DriveKind::Removable,
            detail: "a removable or USB disk".to_string(),
        }),
    });
}

/// The Sync to Eagle confirmation with a counted dry run.
fn scene_sync_to_eagle(state: &mut DesktopState) {
    use phoenix_eagle::sync_back::{EagleNewer, PlannedItem, SyncPlan};
    *state = demo_state(true, ActiveView::SetDetail);
    let item = |n: i64, fields: &[&str]| PlannedItem {
        item_id: n,
        eagle_id: format!("MX27WCY6{n:05}"),
        name: format!("item {n}"),
        fields: fields.iter().map(|f| (*f).to_string()).collect(),
    };
    let plan = SyncPlan {
        new_items: vec![item(1, &["new"]), item(2, &["new"]), item(3, &["new"])].into(),
        changed_items: (10..22).map(|n| item(n, &["tags", "star"])).collect(),
        deleted_items: vec![item(30, &["deleted"])].into(),
        conflicts: vec![item(40, &["changed in Eagle since Suzaku read it"])].into(),
        new_folders: 2,
        folders_changed: true,
        checked_items: 16,
        eagle_newer: Some(EagleNewer {
            items: 7,
            capped: false,
            root_changed: false,
        }),
        ..SyncPlan::default()
    };
    state.eagle_writeback.stage = crate::eagle_writeback::Stage::Confirm {
        plan: Box::new(plan),
        allow_newer: false,
        full: false,
    };
    state.dialog = Some(crate::dialogs::Dialog::SyncToEagle);
}

fn scene_settings_appearance(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::Appearance);
}

fn scene_settings_viewer(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::Viewer);
}

fn scene_settings_autotag(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    plugins::install_scene_plugins(state, &[autotagger::PLUGIN_ID]);
    state.ai_ui.data_root = Some(std::path::PathBuf::from("D:\\Suzaku\\data"));
    state.prefs.ai_models.local.models_dir = "D:\\AI\\models".into();
    state.settings_open = true;
    state.settings_tab = crate::state::SettingsTab::AutoTagging;
}

fn scene_settings_plugins(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::Plugins);
}

fn scene_settings_mcp(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::McpAndSync);
}

fn scene_settings_shortcuts(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::Shortcuts);
}

fn scene_settings_light(state: &mut DesktopState) {
    *state = scene_settings_tab(false, crate::state::SettingsTab::McpAndSync);
}

fn scene_pairing(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.pairing_modal_open = true;
    state.apply_pairing_info(crate::library::DaemonPairingInfo {
        daemon_reachable: true,
        lan_enabled: true,
        pairing_uri: Some(
            "suzaku://pair?url=http://100.64.0.12:47120&token=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&name=My%20Desktop"
                .to_string(),
        ),
        urls: vec![
            "http://100.64.0.12:47120".to_string(),
            "http://desktop.tailnet.ts.net:47120".to_string(),
            "http://192.168.1.42:47120".to_string(),
        ],
        error: None,
        mcp_tool_count: None,
        paired_devices: None,
    });
}

/// Demo actions for the Actions snapshots.
fn demo_actions() -> Vec<actions::ActionDef> {
    use actions::{ActionDef, ActionStep, FolderRef};
    let mut keeper = ActionDef::new(
        "Keeper",
        vec![
            ActionStep::SetFavourite { value: true },
            ActionStep::SetRating { rating: 5 },
            ActionStep::AddTags {
                tags: vec!["keeper".to_string()],
            },
        ],
    );
    keeper.id = "act-keeper".to_string();
    keeper.icon = "star".to_string();
    keeper.color = Some("#F5D90A".to_string());
    keeper.shortcut = Some(crate::state::KeyChord::ctrl("1"));
    let mut archive = ActionDef::new(
        "Archive Kyoto set",
        vec![
            ActionStep::MoveToFolder {
                folder: FolderRef {
                    id: Some(DEMO_SET.0),
                    name: "Kyoto 2025".to_string(),
                    path: "Photography / Travel".to_string(),
                },
            },
            ActionStep::Rename {
                pattern: "{n:3} {name}".to_string(),
            },
            ActionStep::SetSeen { value: true },
        ],
    );
    archive.id = "act-archive".to_string();
    archive.icon = "folder".to_string();
    archive.color = Some("#3E63DD".to_string());
    let mut reject = ActionDef::new(
        "Reject",
        vec![
            ActionStep::AddTags {
                tags: vec!["rejected".to_string()],
            },
            ActionStep::ClearRating,
            ActionStep::MoveToTrash,
        ],
    );
    reject.id = "act-reject".to_string();
    reject.icon = "trash".to_string();
    reject.color = Some("#E5484D".to_string());
    vec![keeper, archive, reject]
}

fn scene_actions(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.actions.loaded_generation = Some(state.actions.library_epoch);
    state.actions.list = demo_actions();
    state.actions.open = true;
    state.multi_selection = (1..=6).map(ItemId).collect();
}

fn scene_actions_empty(state: &mut DesktopState) {
    *state = demo_state(false, ActiveView::SetDetail);
    state.actions.loaded_generation = Some(state.actions.library_epoch);
    state.actions.open = true;
}

fn scene_actions_editor(state: &mut DesktopState) {
    scene_actions(state);
    let def = demo_actions().remove(1);
    state.actions.editor = Some(actions::EditorDraft::from_def(&def, true));
    state.actions.view = actions::PanelView::Editor;
}

fn scene_viewer_pane(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.inspector_open = true;
    state.viewer_pane_open = true;
}

fn scene_viewer_video(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    if let Some(vid) = (0..state.store.len())
        .filter_map(|i| state.store.get(i))
        .find(|it| it.kind == phoenix_core::MediaKind::Video)
        .map(|it| it.id)
    {
        state.open_viewer(vid);
        state.viewer_video_hovering = true;
    }
}

fn scene_viewer_pane_video(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    if let Some(vid) = (0..state.store.len())
        .filter_map(|i| state.store.get(i))
        .find(|it| it.kind == phoenix_core::MediaKind::Video)
        .map(|it| it.id)
    {
        state.select_single(vid);
        state.inspector_extra = None;
    }
    state.inspector_open = true;
    state.viewer_pane_open = true;
    state.viewer_video_hovering = true;
}

fn scene_viewer_video_player(state: &mut DesktopState, which: &str) {
    scene_viewer_video(state);
    viewer::player_scene(state, which);
}

fn scene_viewer_video_help(state: &mut DesktopState) {
    scene_viewer_video_player(state, "help");
}

fn scene_viewer_video_stats(state: &mut DesktopState) {
    scene_viewer_video_player(state, "stats");
}

fn scene_viewer_video_speed(state: &mut DesktopState) {
    scene_viewer_video_player(state, "speed");
}

fn scene_viewer_video_more(state: &mut DesktopState) {
    scene_viewer_video_player(state, "more");
}

fn scene_viewer_video_captions(state: &mut DesktopState) {
    scene_viewer_video_player(state, "captions");
}

fn scene_viewer_video_subtitles(state: &mut DesktopState) {
    scene_viewer_video_player(state, "subtitles");
}

/// The funscript panel in the light theme (the viewer itself keeps its dark room).
fn scene_viewer_video_funscript_light(state: &mut DesktopState) {
    scene_viewer_video_funscript(state);
    state.dark = false;
}

fn scene_viewer_video_funscript(state: &mut DesktopState) {
    scene_viewer_video(state);
    plugins::install_scene_plugins(state, &[funscript::PLUGIN_ID]);
    funscript::scene(state);
}

fn scene_viewer_video_portrait(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    if let Some(vid) = (0..state.store.len())
        .filter_map(|i| state.store.get(i))
        .find(|it| it.kind == phoenix_core::MediaKind::Video)
        .map(|it| it.id)
    {
        state.open_viewer(vid);
        if let Some(detail) = state.selected_item_detail.as_mut() {
            detail.width = 720;
            detail.height = 1280;
        }
        state.viewer_video_hovering = true;
    }
}

fn scene_multiselect(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.filter_bar_open = true;
    for idx in 0..4 {
        if let Some(id) = state.store.id_at(idx) {
            state.multi_selection.insert(id);
        }
    }
}

fn scene_viewer_loupe(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.viewer_open = true;
    state.viewer_loupe_active = true;
}

fn scene_list(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.layout_mode = LayoutMode::List;
    state.filter_bar_open = true;
}

fn scene_set_oled(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.prefs.theme_preset = crate::state::ThemePreset::OledMidnight;
    state.filter_bar_open = true;
}

fn ai_demo_providers() -> Vec<crate::prefs_ext::AiProvider> {
    use crate::prefs_ext::AiProvider;
    vec![
        AiProvider {
            id: "local-llamacpp".into(),
            name: "Local model (llama.cpp)".into(),
            base_url: "http://127.0.0.1:40213/v1".into(),
            models: vec!["Qwen3VL-8B-Instruct-Q4_K_M".into()],
            kind: "llamacpp".into(),
            ..Default::default()
        },
        AiProvider {
            id: "openai".into(),
            name: "OpenAI".into(),
            base_url: "https://api.openai.com/v1".into(),
            models: vec![
                "gpt-4o-mini".into(),
                "gpt-4o".into(),
                "text-embedding-3-small".into(),
            ],
            kind: "openai".into(),
            key_hint: "…a1b2".into(),
            ..Default::default()
        },
        AiProvider {
            id: "opencode-go".into(),
            name: "OpenCode Go".into(),
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            api_key_env: "OPENCODE_API_KEY".into(),
            models: vec!["deepseek-v4.1-flash".into(), "kimi-k3".into()],
            kind: "opencode-go".into(),
            ..Default::default()
        },
        AiProvider {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            base_url: "https://api.deepseek.com".into(),
            kind: "deepseek".into(),
            ..Default::default()
        },
    ]
}

fn scene_prefs_ai_models(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::AiModels);
    state.prefs.ai_models.providers = ai_demo_providers();
    state.ai_ui.section = crate::ai_settings::AiSection::Providers;
    {
        let mut shared = state.ai_rt.lock();
        shared.status.insert(
            "openai".into(),
            crate::ai_settings::StatusLine {
                ok: true,
                text: "Connected: 84 model(s) available".into(),
            },
        );
        shared.status.insert(
            "deepseek".into(),
            crate::ai_settings::StatusLine {
                ok: false,
                text: "401 Unauthorized: Authentication Fails (no api key)".into(),
            },
        );
    }
    state.fill_ai_form_preset("anthropic");
}

fn scene_prefs_ai_tasks(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::AiModels);
    state.prefs.ai_models.providers = ai_demo_providers();
    state.ai_ui.section = crate::ai_settings::AiSection::Tasks;
    state.set_ai_task_model(
        crate::ai_settings::AiTask::Chat,
        "local-llamacpp",
        "Qwen3VL-8B-Instruct-Q4_K_M",
    );
    state.set_ai_task_model(crate::ai_settings::AiTask::Vision, "openai", "gpt-4o");
    state.ai_ui.task_open = Some(crate::ai_settings::AiTask::Vision);
    state.ai_ui.task_provider = Some("openai".into());
}

fn scene_prefs_ai_local(state: &mut DesktopState) {
    use crate::ai_settings::{DlPhase, DownloadEntry, ServerPhase};
    *state = scene_settings_tab(true, crate::state::SettingsTab::AiModels);
    state.prefs.ai_models.providers = ai_demo_providers();
    state.ai_ui.section = crate::ai_settings::AiSection::Local;
    state.ai_ui.data_root = Some(std::path::PathBuf::from("D:\\Suzaku\\data"));
    state.prefs.ai_models.local.models_dir = "D:\\AI\\models".into();
    let mut shared = state.ai_rt.lock();
    shared.server_phase = ServerPhase::Running {
        label: "Qwen3-VL 4B Instruct".into(),
        url: "http://127.0.0.1:40213/v1".into(),
    };
    let mut downloading =
        DownloadEntry::new_for_scene(2, 5_780_000_000, 2_310_000_000, DlPhase::Running);
    downloading.file_index = 1;
    shared.downloads.insert("qwen3-vl-8b".into(), downloading);
    shared.downloads.insert(
        "gemma3-12b".into(),
        DownloadEntry::new_for_scene(2, 8_150_000_000, 3_900_000_000, DlPhase::Paused),
    );
    shared.downloads.insert(
        "qwen3-14b".into(),
        DownloadEntry::new_for_scene(
            1,
            9_000_000_000,
            120_000_000,
            DlPhase::Failed(
                "the connection dropped at 120000000 bytes (connection reset): resume to continue"
                    .into(),
            ),
        ),
    );
}

fn scene_prefs_ai_files(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::AiModels);
    state.prefs.ai_models.providers = ai_demo_providers();
    state.ai_ui.section = crate::ai_settings::AiSection::Files;
    state.prefs.ai_models.local.custom = vec![crate::prefs_ext::CustomLocalModel {
        name: "Gemma 3 27B QAT".into(),
        model_path: "E:\\llm\\gemma-3-27b-it-qat-Q4_0.gguf".into(),
        mmproj_path: "E:\\llm\\mmproj-gemma-3-27b-it-f16.gguf".into(),
    }];
    state.ai_ui.pending_model = Some(std::path::PathBuf::from(
        "E:\\llm\\Mistral-Small-3.2-24B.gguf",
    ));
    state.ai_ui.custom_error = Some("that file is not a valid GGUF model".into());
    state.ai_rt.lock().detected = Some(vec![
        phoenix_ai::client::DetectedServer {
            provider_id: "ollama",
            name: "Ollama",
            base_url: "http://127.0.0.1:11434/v1".into(),
            models: vec![
                crate::ai_settings::model_from_id("qwen3:8b"),
                crate::ai_settings::model_from_id("llava:7b"),
                crate::ai_settings::model_from_id("nomic-embed-text"),
            ],
        },
        phoenix_ai::client::DetectedServer {
            provider_id: "lmstudio",
            name: "LM Studio",
            base_url: "http://127.0.0.1:1234/v1".into(),
            models: vec![crate::ai_settings::model_from_id("qwen3-vl-8b-instruct")],
        },
    ]);
}

fn scene_prefs_password(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::Password);
    state.prefs.theme_preset = crate::state::ThemePreset::OledMidnight;
    state.prefs.lock.password_hash = Some("$argon2id$v=19$m=19456,t=2,p=1$demo$demo".into());
}

fn scene_prefs_sidebar(state: &mut DesktopState) {
    *state = scene_settings_tab(false, crate::state::SettingsTab::Sidebar);
}

fn scene_prefs_controls(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::Controls);
}

fn scene_prefs_auto_import(state: &mut DesktopState) {
    *state = scene_settings_tab(true, crate::state::SettingsTab::AutoImport);
    state.prefs.auto_import.folders = vec![
        crate::prefs_ext::WatchedFolder {
            path: "/home/demo/Downloads/inbox".into(),
            rules: None,
            enabled: true,
        },
        crate::prefs_ext::WatchedFolder {
            path: "/home/demo/Pictures/Screenshots".into(),
            rules: None,
            enabled: false,
        },
    ];
}

fn scene_app_menu(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.app_menu.open = true;
    state.app_menu.section = Some(crate::app_menu::MenuSection::View);
}

/// Edit flyout with an image open in the docked viewer: the rotate / flip / crop entries.
fn scene_app_menu_edit(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.viewer_pane_open = true;
    state.app_menu.open = true;
    state.app_menu.section = Some(crate::app_menu::MenuSection::Edit);
}

/// Find flyout: Quick Switcher, Search by Image, Find Similar.
fn scene_app_menu_find(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.app_menu.open = true;
    state.app_menu.section = Some(crate::app_menu::MenuSection::Find);
}

fn scene_app_menu_light(state: &mut DesktopState) {
    *state = demo_state(false, ActiveView::SetDetail);
    state.app_menu.open = true;
    state.app_menu.section = Some(crate::app_menu::MenuSection::Library);
}

fn scene_app_menu_collapsed(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.sidebar_collapsed = true;
    state.app_menu.open = true;
    state.app_menu.section = Some(crate::app_menu::MenuSection::File);
}

fn scene_locked(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.prefs.lock.password_hash = Some("$argon2id$v=19$m=19456,t=2,p=1$demo$demo".into());
    state.lock_at_launch();
}

fn scene_library_preparing(state: &mut DesktopState) {
    *state = DesktopState::preparing_library(PathBuf::from("/data/libraries/Cosplay/suzaku.db"));
    // Nothing is really opened in a scene.
    state.library_open_job = Some(library_launch::LibraryOpenJob::idle());
    if let Some(p) = state.library_preparing.as_mut() {
        p.stage = library_launch::STAGE_UPGRADING.to_string();
    }
}

/// A switch to another library: the same card, with the library that will follow named.
fn scene_library_switching(state: &mut DesktopState) {
    *state = DesktopState::preparing_library(PathBuf::from("/data/libraries/Portraits/suzaku.db"));
    state.library_open_job = Some(library_launch::LibraryOpenJob::idle());
    if let Some(p) = state.library_preparing.as_mut() {
        p.switching = true;
        p.stage = "Opening the library database…".to_string();
        p.next_path = Some(PathBuf::from("/data/libraries/Cosplay/suzaku.db"));
    }
}

fn scene_library_open_failed(state: &mut DesktopState) {
    scene_library_preparing(state);
    state.library_open_job = None;
    if let Some(p) = state.library_preparing.as_mut() {
        p.error = Some(
            "Could not open /data/libraries/Cosplay/suzaku.db: database is locked by another process"
                .to_string(),
        );
    }
}

fn scene_about(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.app_menu.about_open = true;
}

/// A viewer on a real sample photo (not a pre-posed demo crop), so edits are visible.
fn viewer_edit_base() -> DesktopState {
    let mut state = demo_state(true, ActiveView::SetDetail);
    state.viewer_open = true;
    if let Some(id) = state.selected_item.or_else(|| state.store.first_id()) {
        state.selected_item = Some(id);
        if let Some(path) = assets::design_sample_path(3) {
            if let Ok((w, h)) = image::image_dimensions(&path) {
                state.patch_item(id, |item| {
                    item.width = w;
                    item.height = h;
                });
                // The viewer header and the inspector read the loaded detail first: keep it in
                // step so no readout disagrees with the picture the crop works on.
                if let Some(detail) = state.selected_item_detail.as_mut().filter(|d| d.id == id) {
                    detail.width = w;
                    detail.height = h;
                }
            }
            state.item_media_paths.insert(id, (path, 0));
        }
    }
    state
}

/// A library-style state for the Track B scenes: the demo set with the filter strip open and a
/// few tags in the vocabulary, so the popovers have something to list.
fn scene_filters_base() -> DesktopState {
    let mut state = demo_state(true, ActiveView::AllItems);
    state.filter_bar_open = true;
    for (id, name, group) in [
        (1u32, "kyoto", "places"),
        (2, "kyoto night", "places"),
        (3, "night", "time"),
        (4, "autumn", "time"),
        (5, "street", "scene"),
        (6, "portrait", "scene"),
        (7, "film grain", "style"),
        (8, "neon", "style"),
    ] {
        state.tag_catalog.insert(
            phoenix_core::TagId(id),
            crate::state::TagDisplayInfo {
                name: name.to_string(),
                group: group.to_string(),
            },
        );
    }
    state
}

fn scene_viewer_crop(state: &mut DesktopState) {
    *state = viewer_edit_base();
    state.viewer_inspector_open = false;
    if state.begin_crop() {
        state.crop_set_aspect(crate::crop_geom::AspectPreset::ThreeTwo);
    }
}

fn scene_viewer_edited(state: &mut DesktopState) {
    *state = viewer_edit_base();
    state.viewer_inspector_open = false;
    state.edit_rotate_cw();
    state.edit_flip_horizontal();
    state.viewer_edit.menu = Some(crate::viewer::edit::EditMenu::Tools);
}

fn scene_filter_tags(state: &mut DesktopState) {
    *state = scene_filters_base();
    state.tag_filter_toggle_include(phoenix_core::TagId(1));
    state.tag_filter_toggle_include(phoenix_core::TagId(3));
    state.tag_filter_toggle_exclude(phoenix_core::TagId(8));
    state.extra.size_bytes.min = Some(1_000_000);
    state.extra.has_url = Some(true);
    state.extra.added = crate::filters::TimeFilter::preset(
        crate::filters::TimePreset::Last30Days,
        1_700_000_000_000,
    );
    state.open_filter_popover(crate::filter_ui::FilterKind::Tags, "filter-chip-taglist");
}

fn scene_filter_color(state: &mut DesktopState) {
    *state = scene_filters_base();
    state.set_custom_color(Some(crate::filters::CustomColor {
        r: 244,
        g: 99,
        b: 36,
        tolerance: 40,
    }));
    state.open_filter_popover(crate::filter_ui::FilterKind::Color, "filter-chip-color");
}

fn scene_filter_add(state: &mut DesktopState) {
    *state = scene_filters_base();
    state.orientation_filter = Some(crate::state::OrientationFilter::Landscape);
    state.filter.min_rating = Some(4);
    state.extra.duration_ms.min = Some(10_000);
    state.open_filter_popover(crate::filter_ui::FilterKind::Add, "filter-chip-add");
}

fn scene_filter_shape(state: &mut DesktopState) {
    *state = scene_filters_base();
    state.extra.ratio = Some(crate::filters::RatioFilter::panorama());
    state.open_filter_popover(crate::filter_ui::FilterKind::Shape, "filter-chip-shape");
}

fn scene_view_menu(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetDetail);
    state.filter_bar_open = true;
    state.prefs.view.show_annotation = true;
    state.toggle_header_menu(crate::header_menus::HeaderMenu::View);
}

fn scene_view_menu_light(state: &mut DesktopState) {
    *state = demo_state(false, ActiveView::SetDetail);
    state.filter_bar_open = true;
    state.prefs.always_on_top = true;
    state.toggle_header_menu(crate::header_menus::HeaderMenu::View);
}

fn scene_search_scope(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::AllItems);
    state.filter_bar_open = true;
    state.extra.scope.folder_name = true;
    state.extra.scope.url = false;
    state.toggle_header_menu(crate::header_menus::HeaderMenu::Scope);
}

fn scene_image_search(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::AllItems);
    state.filter_bar_open = true;
    state.selected_item = Some(ItemId(3));
    state.filter_ui.image_note = Some("That is not an image file".to_string());
    state.toggle_header_menu(crate::header_menus::HeaderMenu::ImageSearch);
}

/// Opt-in photographic fixtures. Only these named studies reference the project's
/// design samples. Normal sessions and the generic demo never look for these files.
fn scene_creator_library(state: &mut DesktopState) {
    *state = demo_state(true, ActiveView::SetsGrid);
    state.active_folder = Some(FolderId(10));
    state.sidebar_expanded.insert(FolderId(10));
    state
        .folders
        .retain(|folder| folder.parent_id != Some(FolderId(10)));
    for (id, name) in [
        (1, "Portraits"),
        (10, "Kiri Studio"),
        (11, "Atelier Nao"),
        (12, "Mio Takase"),
        (13, "Iroha Works"),
        (14, "Studio Kai"),
    ] {
        if let Some(folder) = state.folders.iter_mut().find(|f| f.id == FolderId(id)) {
            folder.name = name.to_owned();
        }
    }
    let shoots = [
        ("Lantern District", 4, 48, 6),
        ("Winter Garden", 2, 96, 0),
        ("After Class", 3, 72, 12),
        ("The Sentinel", 9, 54, 0),
        ("Summer Tide", 8, 125, 0),
        ("Violet Stage", 7, 84, 8),
        ("Forest Light", 5, 63, 0),
        ("Mirror World", 13, 46, 0),
        ("Fushimi", 10, 112, 0),
        ("The Library", 12, 35, 0),
        ("Rooftops", 11, 61, 0),
        ("Golden Hour", 16, 42, 0),
    ];
    let mut total = 0;
    for (i, (name, sample, count, unseen)) in shoots.into_iter().enumerate() {
        let mut folder = state.folders[0].clone();
        folder.id = FolderId(100 + i as u32);
        folder.parent_id = Some(FolderId(10));
        folder.pinned = false;
        folder.name = name.to_owned();
        folder.item_count = count;
        folder.unseen_count = unseen;
        folder.sort_order = i as i32;
        folder.modified_at_ms = DEMO_NOW_MS - i as i64 * 30 * 86_400_000;
        state.folder_meta.insert(
            folder.id,
            FolderDisplayMeta {
                cover_path: assets::design_sample_path(sample),
                direct_item_count: count,
                recursive_item_count: count,
                has_direct_items: true,
                newest_item_ms: Some(
                    chrono::NaiveDate::from_ymd_opt(2026, 12 - i as u32, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap()
                        .and_utc()
                        .timestamp_millis(),
                ),
                rating: [5, 4, 0, 5][i % 4],
                ..Default::default()
            },
        );
        total += count;
        state.folders.push(folder);
    }
    let studio = state
        .folders
        .iter_mut()
        .find(|f| f.id == FolderId(10))
        .unwrap();
    studio.item_count = total;
    studio.unseen_count = 26;
    state.scope_summary = Some(state::ScopeSummary {
        folder: studio.id,
        items: total,
        unseen: studio.unseen_count,
        latest: state
            .folders
            .iter()
            .filter(|f| f.parent_id == Some(FolderId(10)))
            .filter_map(|f| Some((state.folder_meta.get(&f.id)?.newest_item_ms?, f.id)))
            .max_by_key(|(date, _)| *date)
            .map(|(_, id)| id),
    });
    if let Some(meta) = state.folder_meta.get_mut(&FolderId(10)) {
        meta.child_count = shoots.len() as u32;
        meta.set_count = meta.child_count;
        meta.recursive_item_count = total;
        meta.cover_path = assets::design_sample_path(4);
    }
    state.touch_folder_tree();
}

fn scene_photo_set(state: &mut DesktopState) {
    scene_creator_library(state);
    state.active_view = ActiveView::SetDetail;
    state.active_folder = Some(DEMO_SET);
    state.inspector_open = true;
    state.grid_columns = 6;
    state.layout_mode = LayoutMode::Masonry;
    let source = assets::design_sample_path(4);
    let mut photos = Vec::new();
    for i in 1..=DEMO_SET_ITEMS {
        let mut photo = demo_summary(i);
        photo.name = format!("Lantern_{i:03}");
        photo.ext = "jpg".into();
        photo.kind = MediaKind::Image;
        photo.duration_ms = None;
        photo.width = 480;
        photo.height = 720;
        photo.rating = if i == 3 {
            4
        } else if i % 7 == 0 {
            5
        } else {
            0
        };
        photo.favourite = i == 3;
        if let Some(path) = &source {
            state
                .item_media_paths
                .insert(photo.id, (path.clone(), ((i + 9) % 12) as u8));
        }
        photos.push(photo);
    }
    state.store = item_store::ItemStore::from_items(photos);
    let mut detail = demo_detail_item();
    detail.id = ItemId(3);
    detail.name = "Lantern_003".into();
    detail.width = 480;
    detail.height = 720;
    detail.annotation = None;
    state.selected_item = Some(detail.id);
    state.multi_selection.insert(detail.id);
    state.selected_item_detail = Some(detail);
    state.inspector_extra = Some(demo_inspector_extra());
    for (id, name, group) in [
        (1, "Kiri", "Creator"),
        (2, "silk", "Material"),
        (3, "cheongsam", "Outfit"),
        (4, "crimson", "Color"),
        (5, "night", "Light"),
        (6, "street", "Scene"),
        (7, "lanterns", "Scene"),
        (11, "bokeh", "Light"),
        (12, "red", "Color"),
    ] {
        state.tag_catalog.insert(
            TagId(id),
            TagDisplayInfo {
                name: name.into(),
                group: group.into(),
            },
        );
    }
}

fn scene_photo_viewer(state: &mut DesktopState) {
    scene_photo_set(state);
    state.viewer_open = true;
}

fn scene_viewer_transform(state: &mut DesktopState) {
    scene_photo_viewer(state);
    state.viewer_edit.menu = Some(viewer::edit::EditMenu::Transform);
}

/// One named `--snap` scene: a label and the function that fills its initial state.
type SceneSetup = fn(&mut DesktopState);

/// Named `--snap` scenes (first seven kept stable for existing snapshot scripts).
/// The smallest window the layout is built for (logical points).
const MIN_WINDOW_SIZE: (f32, f32) = (960.0, 640.0);

const DEMO_SCENES: &[(&str, SceneSetup)] = &[
    ("sets", scene_sets),
    ("set", scene_set),
    ("sets-light", scene_sets_light),
    ("set-light", scene_set_light),
    ("assistant", scene_assistant),
    ("assistant-llm", scene_assistant_llm),
    ("assistant-llm-error", scene_assistant_llm_error),
    ("inspector-describe", scene_inspector_describe),
    (
        "inspector-describe-confirm",
        scene_inspector_describe_confirm,
    ),
    ("viewer", scene_viewer),
    ("palette", scene_palette),
    ("settings-general", scene_settings_general),
    ("settings-storage", scene_settings_storage),
    ("sync-to-eagle", scene_sync_to_eagle),
    ("settings-appearance", scene_settings_appearance),
    ("settings-viewer", scene_settings_viewer),
    ("settings-autotag", scene_settings_autotag),
    ("settings-plugins", scene_settings_plugins),
    ("settings-mcp", scene_settings_mcp),
    ("settings-shortcuts", scene_settings_shortcuts),
    ("settings-light", scene_settings_light),
    ("pairing", scene_pairing),
    ("multiselect", scene_multiselect),
    ("viewer-loupe", scene_viewer_loupe),
    ("viewer-pane", scene_viewer_pane),
    ("viewer-video", scene_viewer_video),
    ("viewer-pane-video", scene_viewer_pane_video),
    ("viewer-video-portrait", scene_viewer_video_portrait),
    ("viewer-video-help", scene_viewer_video_help),
    ("viewer-video-stats", scene_viewer_video_stats),
    ("viewer-video-speed", scene_viewer_video_speed),
    ("viewer-video-more", scene_viewer_video_more),
    ("viewer-video-captions", scene_viewer_video_captions),
    ("viewer-video-subtitles", scene_viewer_video_subtitles),
    ("viewer-video-funscript", scene_viewer_video_funscript),
    (
        "viewer-video-funscript-light",
        scene_viewer_video_funscript_light,
    ),
    ("set-oled", scene_set_oled),
    ("list", scene_list),
    ("prefs-ai-models", scene_prefs_ai_models),
    ("prefs-ai-tasks", scene_prefs_ai_tasks),
    ("prefs-ai-local", scene_prefs_ai_local),
    ("prefs-ai-files", scene_prefs_ai_files),
    ("prefs-password-oled", scene_prefs_password),
    ("prefs-sidebar-light", scene_prefs_sidebar),
    ("prefs-controls", scene_prefs_controls),
    ("prefs-auto-import", scene_prefs_auto_import),
    ("app-menu", scene_app_menu),
    ("app-menu-edit", scene_app_menu_edit),
    ("app-menu-find", scene_app_menu_find),
    ("app-menu-light", scene_app_menu_light),
    ("app-menu-collapsed", scene_app_menu_collapsed),
    ("locked", scene_locked),
    ("library-preparing", scene_library_preparing),
    ("library-switching", scene_library_switching),
    ("library-open-failed", scene_library_open_failed),
    ("about", scene_about),
    ("quick-switcher", quick_switcher::scene_folders),
    (
        "quick-switcher-filter",
        quick_switcher::scene_folders_filtered,
    ),
    ("quick-switcher-tags", quick_switcher::scene_tags),
    (
        "quick-switcher-tags-light",
        quick_switcher::scene_tags_light,
    ),
    ("quick-switcher-smart", quick_switcher::scene_smart_folders),
    ("actions", scene_actions),
    ("actions-empty", scene_actions_empty),
    ("actions-editor", scene_actions_editor),
    ("viewer-crop", scene_viewer_crop),
    ("viewer-edited", scene_viewer_edited),
    ("viewer-transform", scene_viewer_transform),
    ("filter-tags", scene_filter_tags),
    ("filter-color", scene_filter_color),
    ("filter-add", scene_filter_add),
    ("filter-shape", scene_filter_shape),
    ("view-menu", scene_view_menu),
    ("view-menu-light", scene_view_menu_light),
    ("search-scope", scene_search_scope),
    ("image-search", scene_image_search),
    ("creator-library", scene_creator_library),
    ("photo-set", scene_photo_set),
    ("photo-viewer", scene_photo_viewer),
    ("subfolders-top", |s| {
        scene_subfolder_dock(s, true, SubfolderDock::Top)
    }),
    ("subfolders-bottom", |s| {
        scene_subfolder_dock(s, true, SubfolderDock::Bottom)
    }),
    ("subfolders-left", |s| {
        scene_subfolder_dock(s, true, SubfolderDock::Left)
    }),
    ("subfolders-right", |s| {
        scene_subfolder_dock(s, true, SubfolderDock::Right)
    }),
    ("subfolders-top-light", |s| {
        scene_subfolder_dock(s, false, SubfolderDock::Top)
    }),
    ("subfolders-bottom-light", |s| {
        scene_subfolder_dock(s, false, SubfolderDock::Bottom)
    }),
    ("subfolders-left-light", |s| {
        scene_subfolder_dock(s, false, SubfolderDock::Left)
    }),
    ("subfolders-right-light", |s| {
        scene_subfolder_dock(s, false, SubfolderDock::Right)
    }),
    ("runner-popover", |s| *s = runner_ui::scene_popover(true)),
    ("runner-popover-light", |s| {
        *s = runner_ui::scene_popover(false)
    }),
    ("funscript-devices", |s| {
        *s = demo_state(true, ActiveView::SetDetail);
        plugins::install_scene_plugins(s, &[funscript::PLUGIN_ID]);
        s.runner_panel = Some(funscript::PLUGIN_ID.into());
        s.funscript_ui.fill(Default::default());
    }),
    ("tagger-run", |s| {
        *s = runner_ui::scene_tagger(true, autotagger::Tab::Run)
    }),
    ("tagger-run-light", |s| {
        *s = runner_ui::scene_tagger(false, autotagger::Tab::Run)
    }),
    ("tagger-selection", |s| {
        *s = runner_ui::scene_selection(true)
    }),
    ("tagger-selection-light", |s| {
        *s = runner_ui::scene_selection(false)
    }),
    ("tagger-thresholds", |s| {
        *s = runner_ui::scene_tagger(true, autotagger::Tab::Thresholds)
    }),
    ("tagger-thresholds-light", |s| {
        *s = runner_ui::scene_tagger(false, autotagger::Tab::Thresholds)
    }),
    ("tagger-labels", |s| {
        *s = runner_ui::scene_tagger(true, autotagger::Tab::Labels)
    }),
    ("tagger-folders", |s| {
        *s = runner_ui::scene_tagger(true, autotagger::Tab::Folders)
    }),
    ("tagger-models", |s| {
        *s = runner_ui::scene_tagger(true, autotagger::Tab::Models)
    }),
    ("tagger-models-light", |s| {
        *s = runner_ui::scene_tagger(false, autotagger::Tab::Models)
    }),
];

/// Only Rune can tell whether the process will actually render offscreen.
/// Packaged builds without developer tools reject `--snap` before opening a library.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LaunchMode {
    Desktop,
    Demo,
    Offscreen,
}

impl LaunchMode {
    fn parse(args: &[String], offscreen: bool) -> Result<Self, &'static str> {
        let has = |flag: &str| {
            args.iter().any(|arg| {
                arg == flag
                    || arg
                        .strip_prefix(flag)
                        .is_some_and(|tail| tail.starts_with('='))
            })
        };
        if has("--snap") && !offscreen {
            return Err("--snap requires a debug build or a build with the rune/tooling feature");
        }
        Ok(
            if has("--scene") || args.iter().any(|arg| arg == "--demo") {
                Self::Demo
            } else if offscreen {
                Self::Offscreen
            } else {
                Self::Desktop
            },
        )
    }

    fn current() -> Self {
        static MODE: std::sync::OnceLock<LaunchMode> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            let args = std::env::args().skip(1).collect::<Vec<_>>();
            Self::parse(&args, rune::is_headless()).unwrap_or_else(|message| {
                eprintln!("Suzaku: {message}");
                std::process::exit(2);
            })
        })
    }
}

/// Use the same default catalog the daemon would create on first launch. Otherwise the
/// window stays in an unsaved demo that cannot import files until the next launch.
fn default_launch_db(mode: LaunchMode, path: PathBuf) -> Option<PathBuf> {
    match mode {
        LaunchMode::Desktop => Some(path),
        LaunchMode::Offscreen if phoenix_db::layout::database_known(&path) => Some(path),
        _ => None,
    }
}

/// Open the explicit or default library, including a moved or disconnected one.
/// A failed desktop open shows the recovery screen. Only offscreen runs fall back to
/// a demo with an error. Explicit demos and scenes use the generic fixture.
fn initial_state() -> DesktopState {
    let args: Vec<String> = std::env::args().collect();
    let mode = LaunchMode::current();
    let explicit_db = args
        .windows(2)
        .find(|w| w[0] == "--db")
        .map(|w| PathBuf::from(&w[1]));

    let db_path = if mode == LaunchMode::Demo {
        None
    } else {
        explicit_db.or_else(|| {
            LiveLibrary::default_db_path().and_then(|path| default_launch_db(mode, path))
        })
    };
    // Offscreen runs have no event loop to deliver an off-thread open to.
    initial_state_for(db_path, mode == LaunchMode::Desktop)
}

/// [`initial_state`] for a known database path. With `open_in_background` the window state
/// only *names* the library ("Preparing library…"): opening it (and migrating an old schema,
/// which can take minutes) happens on a worker once `on_setup` has installed the waker, and
/// the result is installed through `DesktopState::drain_library_open`. Without it (headless
/// snapshots) the library opens right here.
fn initial_state_for(db_path: Option<PathBuf>, open_in_background: bool) -> DesktopState {
    if open_in_background {
        if let Some(path) = db_path {
            return DesktopState::preparing_library(path);
        }
        return demo_state(true, ActiveView::AllItems);
    }

    let mut open_error: Option<String> = None;
    let opened = db_path.and_then(|path| {
        match LiveLibrary::open_prepared(&path, &mut |_| {})
            .and_then(|lib| lib.bootstrap().map(|boot| (lib, boot)))
        {
            Ok(pair) => Some(pair),
            Err(e) => {
                eprintln!("suzaku: cannot open library {}: {e}", path.display());
                // Lead with the innermost cause: the footer truncates long text.
                let full = e.to_string();
                let cause = full.rsplit(": ").next().unwrap_or(&full).to_string();
                open_error = Some(format!("Demo only: library failed to open ({cause})"));
                None
            }
        }
    });

    if let Some((lib, boot)) = opened {
        return live_state(Arc::new(lib), boot);
    }

    let mut demo = demo_state(true, ActiveView::AllItems);
    // A real library exists but failed to open: say so instead of passing the demo off as it.
    if let Some(msg) = open_error {
        demo.library_open_error = Some(msg);
    }
    demo
}

/// The state for an opened library: `All Items`, justified layout, the library's saved smart
/// folders, and no Eagle plugin discovery (D38).
fn live_state(lib: Arc<LiveLibrary>, boot: library::LoadedLibraryBootstrap) -> DesktopState {
    // The first query starts in `on_setup`, once the UI waker exists: started here it would run
    // inline (no waker yet), block the window on the full snapshot scan and leave the item
    // store without a waker, so chunks past the first page would never load.
    DesktopState::from_library(lib, boot)
}

/// Loopback address the background `phoenixd` tray server listens on by default.
#[cfg(not(test))]
const DAEMON_ADDR: &str = "127.0.0.1:47120";

/// Starts the sibling `phoenixd` (tray server) detached when nothing listens on the default
/// port. Runs on a background thread so the window never waits on the probe; on Windows the
/// child gets `CREATE_NO_WINDOW`, so no console flashes.
#[cfg(not(test))]
fn spawn_daemon_if_needed(db: Option<std::path::PathBuf>) {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    let Ok(addr) = DAEMON_ADDR.parse::<SocketAddr>() else {
        return;
    };
    if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
        return;
    }
    let Some(daemon) = library::local_daemon_binary() else {
        return;
    };
    let mut cmd = std::process::Command::new(daemon);
    // Suzaku shows its own tray icon while running; `--tray-fallback` keeps the daemon icon
    // hidden while Desktop owns a visible tray icon and automatically takes over the Windows tray
    // if Desktop exits or cannot register a tray icon.
    cmd.arg("--tray-fallback");
    if let Some(db) = db {
        cmd.arg("--db").arg(db);
        if let Some(dir) = phoenix_db::layout::user_dir() {
            cmd.arg("--data-dir").arg(dir);
        }
    }
    // Detached: breaks away from parent Windows Job Objects and starts a new Unix session so the
    // background server reliably outlives Suzaku Desktop and keeps MCP & mobile sync alive.
    let _ = phoenix_proc::spawn_detached(&mut cmd);
}

fn on_setup(state: &mut DesktopState, waker: Waker) {
    state.scrub.set_waker(waker.clone());
    state.folder_scrub.set_waker(waker.clone());
    state.waker = Some(waker.clone());
    state.wire_catalog_recheck();
    if state.live_library.is_some() {
        state.refresh_tag_recursive_counts();
    }
    // The sibling `phoenixd` tray server starts only once the library is open and migrated
    // (`drain_library_open`; right here when there is no library to wait for), so the two
    // processes never queue behind each other's first-launch schema migration.
    #[cfg(not(test))]
    {
        let mode = LaunchMode::current();
        // Apply after Rune installs the scene so even scenes with a named preset can
        // be compared under identical lighting. Never read or save live preferences.
        if mode == LaunchMode::Demo && rune::is_headless() {
            use crate::state::ThemePreset;
            if let Ok(mode) = std::env::var("SUZAKU_SNAPSHOT_THEME") {
                let preset = match mode.as_str() {
                    "dark" => ThemePreset::ObsidianStudio,
                    "light" => ThemePreset::MuseumAlabaster,
                    "oled" => ThemePreset::OledMidnight,
                    _ => panic!("SUZAKU_SNAPSHOT_THEME must be dark, light or oled"),
                };
                state.dark = preset.is_dark();
                state.prefs.theme_preset = preset;
            }
        }
        if mode == LaunchMode::Desktop {
            state.apply_loaded_prefs(crate::state::DesktopPreferences::load());
            state.prefs.save_if_missing();
            state.refresh_wd3();
            state.refresh_siglip2();
            plugins::setup_discovery(state, waker.clone());
            plugin_jobs::global().set_waker(waker.clone());
            // A library password locks the window from the first frame.
            state.lock_at_launch();
            // A settings file that could not be read in full (a lost password lock, an
            // unreadable file that will not be overwritten) is told, not hidden: right away,
            // or after the unlock when the lock screen covers the window.
            if let Some(notice) = crate::prefs_lenient::take_notice() {
                state.show_launch_notice(notice);
            }
            updates::setup(state);
            // Only after the saved prefs are in: remembering saves them.
            if let Some(path) = state.active_library_path() {
                state.remember_recent_library(&path);
            }
            if let Some(preparing) = state.library_preparing.as_mut() {
                preparing.daemon_after_open = true;
            } else {
                let db = state.active_library_path();
                std::thread::spawn(move || spawn_daemon_if_needed(db));
            }
            start_mcp_desktop_bridge(waker);
            // The tray icon goes up inside the running event loop (macOS needs the app object).
            if let Err(e) = tray_app::install_tray(
                &state.prefs,
                state.has_adopted_eagle_library(),
                state.tray_server_status(),
                state.tray_ready_update(),
                state.click_through,
            ) {
                eprintln!("suzaku: no system tray icon ({e})");
                // Started hidden but nothing can bring the window back: show it now.
                if let Some(handle) = tray_app::app_handle() {
                    handle.open();
                }
            } else {
                tray_app::start_tray_host_probe(state.waker.clone());
            }
            state.reconcile_start_at_boot();
            state.eagle_watcher_enabled = true;
            state.sync_eagle_watcher();
            state.auto_sync_eagle_on_launch();
        }
    }
    // A library that was only named at launch opens now, off the UI thread.
    state.begin_library_open();
    // First library query: asynchronous now that the waker is installed.
    if state.live_library.is_some() {
        state.refresh_live_query();
    }
}

/// The daemon waits eight seconds from enqueue. Allow two seconds for a
/// missed poll, four for discovery or reload and leave time to post the reply.
const PLUGIN_REQUEST_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);

/// Incoming remote control command queued by the always-on `phoenixd` MCP server.
struct PendingMcpCommand {
    deadline: std::time::Instant,
    id: String,
    raw_action: serde_json::Value,
}

impl PendingMcpCommand {
    fn waiting_for_plugins(&self, ready: bool, now: std::time::Instant) -> bool {
        !ready && now < self.deadline && plugins::needs_discovery(&self.raw_action)
    }

    fn deadline_error(&self, ready: bool, now: std::time::Instant) -> Option<&'static str> {
        if now < self.deadline || !plugins::needs_discovery(&self.raw_action) {
            return None;
        }
        if !ready {
            return Some("Plugin discovery timed out. Try again later.");
        }
        // A late read can still use the ready snapshot. Never apply an
        // expired management command after the client may have moved on.
        (self.raw_action["type"] == "manage_plugin")
            .then_some("Plugin request expired before it could run. Try again.")
    }
}

#[cfg(not(test))]
static MCP_INBOX: std::sync::OnceLock<std::sync::Mutex<Vec<PendingMcpCommand>>> =
    std::sync::OnceLock::new();

#[cfg(not(test))]
fn mcp_daemon_endpoint() -> Option<(u16, Option<String>)> {
    let data_dir = LiveLibrary::user_dir()?;
    let port = phoenix_protocol::loopback::read_daemon_port(&data_dir);
    // Use ONLY the primary per-run daemon token (`rpc.token`), never `mobile.token`.
    let token = phoenix_protocol::loopback::read_rpc_token(&data_dir);
    Some((port, token))
}

/// Minimal zero-dependency loopback HTTP/1.1 JSON client for talking to the sibling `phoenixd`.
#[cfg(not(test))]
fn loopback_http_json(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&serde_json::Value>,
    read_timeout: std::time::Duration,
) -> Option<serde_json::Value> {
    use phoenix_protocol::loopback::{DEFAULT_MAX_RESPONSE_BYTES, LoopbackRequest, send_request};

    let payload = body.and_then(|v| serde_json::to_vec(v).ok());
    let resp = send_request(LoopbackRequest {
        port,
        method,
        path,
        token,
        body: payload.as_deref(),
        connect_timeout: std::time::Duration::from_millis(300),
        read_timeout,
        write_timeout: std::time::Duration::from_secs(2),
        max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
    })
    .ok()?;
    if resp.status != 200 {
        return None;
    }
    serde_json::from_slice(&resp.body).ok()
}

#[cfg(not(test))]
static MCP_BRIDGE_STOPPING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Background worker that long-polls `phoenixd`'s `/api/desktop/poll` over loopback so external
/// MCP clients can inspect and drive the live Suzaku Desktop app with near-zero latency.
#[cfg(not(test))]
fn start_mcp_desktop_bridge(waker: Waker) {
    MCP_BRIDGE_STOPPING.store(false, std::sync::atomic::Ordering::Release);
    let inbox = MCP_INBOX.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    std::thread::Builder::new()
        .name("suzaku-mcp-bridge".to_string())
        .spawn(move || {
            while !MCP_BRIDGE_STOPPING.load(std::sync::atomic::Ordering::Acquire) {
                let Some((port, token)) = mcp_daemon_endpoint() else {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    continue;
                };
                if MCP_BRIDGE_STOPPING.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let poll_path = if tray_app::tray_visible_for_bridge() {
                    "/api/desktop/poll?tray=1"
                } else {
                    "/api/desktop/poll?tray=0"
                };
                match loopback_http_json(
                    port,
                    "GET",
                    poll_path,
                    token.as_deref(),
                    None,
                    std::time::Duration::from_secs(4),
                ) {
                    Some(body) => {
                        if MCP_BRIDGE_STOPPING.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        if let Some(cmds) = body.get("commands").and_then(|v| v.as_array())
                            && !cmds.is_empty()
                        {
                            let mut pushed = false;
                            if let Ok(mut guard) = inbox.lock() {
                                for c in cmds {
                                    if let Some(id) = c.get("id").and_then(|v| v.as_str()) {
                                        guard.push(PendingMcpCommand {
                                            deadline: std::time::Instant::now()
                                                + PLUGIN_REQUEST_BUDGET,
                                            id: id.to_string(),
                                            raw_action: c
                                                .get("action")
                                                .cloned()
                                                .unwrap_or(serde_json::Value::Null),
                                        });
                                        pushed = true;
                                    }
                                }
                            }
                            if pushed {
                                waker();
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(60));
                    }
                    None => {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                }
            }
        })
        .ok();
}

#[cfg(not(test))]
fn drain_mcp_commands(state: &mut DesktopState, tx: &mut Tx) -> bool {
    let Some(inbox) = MCP_INBOX.get() else {
        return false;
    };
    let cmds: Vec<PendingMcpCommand> = {
        let Ok(mut guard) = inbox.lock() else {
            return false;
        };
        if guard.is_empty() {
            return false;
        }
        let ready = plugins::ready();
        let now = std::time::Instant::now();
        let due = guard
            .extract_if(.., |cmd| !cmd.waiting_for_plugins(ready, now))
            .collect();
        if let Some(deadline) = guard.iter().map(|cmd| cmd.deadline).min() {
            tx.wake_after(deadline.saturating_duration_since(now));
        }
        due
    };
    if cmds.is_empty() {
        return false;
    }
    let mut results = Vec::with_capacity(cmds.len());
    for cmd in cmds {
        if let Some(message) = cmd.deadline_error(plugins::ready(), std::time::Instant::now()) {
            let error = app_control::AppActionResult::err(message);
            results.push((cmd.id, error, None, cmd.deadline));
            continue;
        }
        let mut scan = None;
        let res = match serde_json::from_value::<app_control::AppAction>(cmd.raw_action) {
            Ok(action) => {
                let reload = matches!(&action, app_control::AppAction::ManagePlugin { action, .. }
                    if action.trim().eq_ignore_ascii_case("reload"));
                let result = app_control::apply_app_action_with_origin(
                    state,
                    action,
                    app_control::ActionOrigin::Mcp,
                );
                // Only an authorised reload has a deferred reply. Preserve
                // the list response without waiting for the scan on the UI.
                if reload && result.ok {
                    scan.clone_from(&state.plugin_scan);
                }
                result
            }
            Err(err) => {
                app_control::AppActionResult::err(format!("Invalid AppAction payload: {err}"))
            }
        };
        results.push((cmd.id, res, scan, cmd.deadline));
    }
    std::thread::spawn(move || {
        if let Some((port, token)) = mcp_daemon_endpoint() {
            results.sort_by_key(|(_, _, scan, _)| scan.is_some());
            for (id, result, scan, deadline) in results {
                let result = scan.map_or(result, |scan| scan.mcp_result(deadline));
                let payload = serde_json::json!({
                    "id": id,
                    "result": result,
                });
                let _ = loopback_http_json(
                    port,
                    "POST",
                    "/api/desktop/result",
                    token.as_deref(),
                    Some(&payload),
                    (deadline + std::time::Duration::from_secs(1))
                        .saturating_duration_since(std::time::Instant::now())
                        .clamp(
                            std::time::Duration::from_millis(500),
                            std::time::Duration::from_secs(3),
                        ),
                );
            }
        }
    });
    true
}

fn on_poll(state: &mut DesktopState, now_s: f64, tx: &mut Tx) -> bool {
    viewer::reveal_filmstrip_selection(state, tx);
    #[cfg(not(test))]
    let mcp_ran = drain_mcp_commands(state, tx);
    #[cfg(test)]
    let mcp_ran = false;
    let plugin_scan = plugins::drain_plugin_scan(state);
    let plugin_ran = plugins::drain_plugin_completions(state);
    let actions_ran = actions::drain_action_results(state);
    // At most one overlay at a time: the newest opener wins.
    let overlay_closed = state.arbitrate_overlays();
    let autotag_ran = state.drain_auto_tag() | state.poll_wd3(tx) | state.poll_siglip2(tx);
    // Batch commands and plugins can request setup without a window handle.
    if state.viewer_open
        && state.settings_open
        && state.settings_tab == state::SettingsTab::AutoTagging
    {
        viewer::leave_for_panel(state, tx);
    }
    let image_search_ran =
        state.drain_image_search() | state.drain_annotations() | state.drain_tag_usage();
    // A relative date filter rolls over at local midnight (checked twice a minute while one is set).
    let new_day = state.refresh_on_new_day();
    if state.extra.has_relative_dates() {
        tx.wake_after(std::time::Duration::from_secs(30));
    }
    // Apply a finished off-thread library query before anything else reads the item store.
    let drained = state.drain_live_query();
    // Folder covers, selection detail, and batch metadata arrive the same way.
    let aux = state.drain_aux();
    let board_saved = state.drain_board_autosave() | state.drain_board_export();
    state.sync_batch_edits_selection();
    if let Some(wait) = state.poll_scope_summary() {
        tx.wake_after(wait);
    }
    if let Some(wait) = state.poll_smart_folder_counts() {
        tx.wake_after(wait);
    }
    if let Some(wait) = state.poll_prewarm() {
        tx.wake_after(wait);
    }
    // Hydrated item chunks (rows for cards that were drawn as skeletons).
    let hydrated = state.drain_hydration();
    // A finished video or folder scrub strip repaints the hovered card or the viewer preview.
    let scrubbed = state.scrub.take_dirty(&mut state.last_scrub_epoch)
        | state
            .folder_scrub
            .take_dirty(&mut state.last_folder_scrub_epoch)
        | state.flush_scrub_unavailable_toast();
    // Newly decoded thumbnails and covers paint at once, without waiting for a scroll, click
    // or hover (one repaint per poll however many images finished).
    let decoded = state.poll_decode_epoch();
    let grayscale_done = state.poll_grayscale_epoch();
    let font_done = state.poll_font_preview_epoch();
    let model3d_done = state.poll_model3d_preview_epoch();
    let bookmark_done = state.poll_bookmark_preview_epoch();
    let funscript_preview_done = state.poll_funscript_preview_epoch();
    // A huge snapshot's justified packing finished on its worker thread.
    let packed = state.drain_layout();
    // An adopted library finished in the background: switch to it.
    let switched = state.drain_library_job() | state.drain_library_open();
    let snapshot_saved = state.drain_library_snapshot() | state.drain_backup_jobs();
    let eagle_synced = state.drain_eagle_sync_job() | state.drain_eagle_writeback();
    let login_item = state.drain_login_item_job();
    let lock_job = state.drain_lock_job() | state.drain_folder_unlock_job();
    // A hidden Actions draft returns once the lock and any dialog are gone.
    let actions_resumed = state.resume_actions_if_idle();
    let ai_import =
        state.drain_ai_import() | state.drain_ai_events() | state.drain_assistant_events();
    if state.sync_auto_import(std::time::Instant::now()) {
        tx.wake_after(auto_import::RECHECK_EVERY);
    }
    // A library switch can add or drop the tray's Sync from another app item, and the server
    // probe updates its Suzaku Server section (no-op when unchanged).
    if let Some(wait) = state.poll_server_status(std::time::Instant::now()) {
        tx.wake_after(wait);
    }
    let installed = updates::poll(state, tx)
        | plugins::drain_plugin_install(state)
        | plugins::drain_plugins_folder(state, tx)
        | plugin_store_ui::drain_job(state)
        | auto_filing_ui::drain_job(state)
        | runner_ui::drain(state, tx)
        | open_link::show_pending(state)
        | crate::grid::drain_copy_image(state, tx);
    window_pin::reconcile();
    if window_pin::take_reconcile_wake() {
        tx.wake_after(std::time::Duration::from_millis(80));
    }
    let click_through_before = state.click_through;
    let toast_before = state.status_toast.clone();
    if let Some(wait) = tray_app::poll_tray_registration(now_s) {
        tx.wake_after(wait);
    }
    if let Some(wait) = tray_app::poll_click_through_tray_host(state, now_s) {
        tx.wake_after(wait);
    }
    if state.click_through && !window_pin::is_click_through() {
        state.click_through = false;
        window_pin::sync_always_on_top();
    }
    let click_through_changed =
        state.click_through != click_through_before || state.status_toast != toast_before;
    state.sync_tray_menu();
    // Transient toasts and the zoom badge dismiss themselves; keep waking until they have.
    let toast_ticked = state.tick_status_toast(now_s);
    if state.has_pending_auto_dismiss() {
        tx.wake_after(std::time::Duration::from_millis(150));
    }
    let inner = on_poll_inner(state, now_s);
    if let Some(wait) = state.poll_board_autosave_wait() {
        tx.wake_after(wait);
    }
    inner
        || overlay_closed
        || image_search_ran
        || new_day
        || switched
        || snapshot_saved
        || board_saved
        || eagle_synced
        || login_item
        || lock_job
        || actions_resumed
        || ai_import
        || installed
        || click_through_changed
        || toast_ticked
        || drained
        || aux
        || hydrated
        || scrubbed
        || decoded
        || grayscale_done
        || font_done
        || model3d_done
        || bookmark_done
        || funscript_preview_done
        || packed
        || mcp_ran
        || plugin_scan
        || plugin_ran
        || actions_ran
        || autotag_ran
        || crate::grid::drain_masonry_layout()
}

fn on_poll_inner(state: &mut DesktopState, now_s: f64) -> bool {
    let tapped = viewer::tick_chrome_tap(state)
        | state.finish_random_image_poll()
        | state.poll_board_autosave();
    let idle_fade_due = viewer::note_viewer_clock(state, now_s);
    let crop_opened = state.poll_pending_crop();
    state.sync_ui_prefs();
    // Playing a video in the viewer steps through its preview frames.
    let extras = viewer::poll_player_extras(state, now_s) | funscript::poll(state, now_s);
    let playing =
        viewer::tick_playback(state, now_s) || idle_fade_due || crop_opened || tapped || extras;
    // A layout change (mode, zoom, width) rebased the scroll while drawing: persist it.
    let rebased = state.apply_pending_scroll();
    if state.viewer_open && state.viewer_slideshow {
        if state.viewer_slideshow_last_s == 0.0 {
            state.viewer_slideshow_last_s = now_s;
            return playing || rebased;
        }
        let interval = state.viewer_slideshow_interval_s.clamp(0.5, 60.0);
        if now_s - state.viewer_slideshow_last_s >= interval {
            state.viewer_slideshow_last_s = now_s;
            let len = state.store.len();
            if len > 1 {
                if state.viewer_slideshow_shuffle {
                    let seed = (now_s.to_bits()).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    let cur = state
                        .selected_item
                        .and_then(|id| state.store.index_of(id))
                        .unwrap_or(0);
                    let mut next = (seed as usize) % len;
                    if next == cur {
                        next = (next + 1) % len;
                    }
                    if let Some(id) = state.store.id_at(next) {
                        state.select_single(id);
                    }
                } else {
                    let cur = state
                        .selected_item
                        .and_then(|id| state.store.index_of(id))
                        .unwrap_or(0);
                    if cur + 1 < len {
                        state.select_next_item();
                    } else if state.viewer_slideshow_loop {
                        if let Some(first) = state.store.first_id() {
                            state.select_single(first);
                        }
                    } else {
                        state.viewer_slideshow = false;
                        state.status_toast = Some("Slideshow finished".to_string());
                    }
                }
            }
            return true;
        }
    } else {
        state.viewer_slideshow_last_s = 0.0;
    }
    playing || rebased
}

fn main() {
    // Before anything else: on macOS this binary is also the watchdog that stops a local
    // model server when Suzaku dies (`phoenix_ai::process_guard`); as one it never returns.
    phoenix_ai::process_guard::run_watchdog_if_requested();
    let spec = AppSpec::<DesktopState> {
        scenes: DEMO_SCENES,
        setup: Some(on_setup),
        poll: Some(on_poll),
        on_key: Some(on_key),
        ..AppSpec::new(APP_NAME, (1440.0, 900.0), initial_state, view)
    };
    let args: Vec<String> = std::env::args().collect();
    let headless = LaunchMode::current() != LaunchMode::Desktop;
    // One Suzaku per user session: with Keep Running in Background the app outlives its window,
    // so a later launch (a shortcut click, a boot item) must reach that process — rune brings
    // its window forward — instead of starting a second catalog, watcher and sync that would
    // write the same database. The claim is the first thing that happens (nothing here before
    // it touches the disk), and rune answers later launches from a thread of its own: opening
    // the library, a migration of a 1.5M-item database or the first sync can run for far longer
    // than the ~5 s a launch waits for an answer without ever making it start a second copy.
    // Rune hands a later launch's full arguments (and working directory) to the running
    // process through `App::on_open_args`; Suzaku registers no such hook, so `--db <path>` and
    // `--minimized` of a second launch are dropped on purpose — the running instance already
    // owns its library and its window; switch libraries from within it. `suzaku://`
    // links still reach `open_link::on_open_url`.
    rune::url_schemes([open_link::SCHEME]);
    if !headless && !rune::single_instance(tray_app::TRAY_ID) {
        return;
    }
    if !headless {
        if !MICROSOFT_STORE {
            open_link::register_scheme();
        }
        // Runs before any local model can start, so it never races a new pid entry. What makes
        // it safe is the reaper's own check (only orphaned `llama-server`s, parent pid 1), not
        // the instance check above: from a macOS app bundle `single_instance` always succeeds,
        // and a server of another live Suzaku is never orphaned.
        ai_settings::reap_stale_local_servers();
        crash_reports::install();
    }
    if !headless {
        #[cfg(not(test))]
        plugins::start_discovery();
    }
    let saved = if headless {
        crate::state::DesktopPreferences::default()
    } else {
        crate::state::DesktopPreferences::load()
    };
    let minimized = tray_app::starts_minimized(
        headless,
        tray_app::cli_wants_minimized(&args),
        saved.start_minimized,
    );
    // No OS titlebar: the 42 pt toolbar is the titlebar band (`header::header_view`). Rune keeps
    // the macOS traffic lights and draws the Windows / GNOME caption buttons over it.
    // `keep_running`: closing the window hides it to the tray (catalog, GPU and watchers stay
    // warm); `tray_app::on_close_request` quits instead when Keep Running in Background is off
    // or no tray icon is up.
    window_pin::init(saved.always_on_top, saved.window_opacity);
    let mut app = rune::App::new(spec)
        .on_key_capture(viewer::capture_player_space)
        .titlebar(rune::Titlebar::new(TOOLBAR_HEIGHT))
        // Below this the sidebar, the grid and the inspector no longer fit side by side.
        .window_options({
            let mut opts = rune::WindowOptions::default();
            opts.min_size = Some(MIN_WINDOW_SIZE);
            opts
        })
        .on_window(window_pin::on_window)
        .on_popup_menu(popup::receive)
        .on_open_url(open_link::on_open_url)
        .keep_running()
        .on_close_request(tray_app::on_close_request)
        .on_close(tray_app::on_close);
    if !headless {
        #[cfg(target_os = "windows")]
        rune::set_app_icon_resource(1);
        #[cfg(not(target_os = "windows"))]
        let _ = rune::set_app_icon_choice(rune::AppIcon::Pair {
            light: assets::APP_ICON_LIGHT_256_PNG.to_vec(),
            dark: assets::APP_ICON_DARK_256_PNG.to_vec(),
        });
        tray_app::prepare(app.handle());
        tray_app::set_started_minimized(minimized);
        if minimized {
            app = app.windowless();
        }
    }
    // Rune normally terminates the process inside run(), including for Quit from
    // the tray. Its last hook runs after windows close and before that exit.
    rune::fast_exit(finish_quit);
    app.run();
    // Headless and orderly runs can return instead.
    finish_quit();
}

fn notify_daemon_desktop_disconnect() {
    #[cfg(not(test))]
    {
        // Stop issuing new bridge long-polls before sending disconnect so a concurrent poll cannot
        // flip `is_desktop_connected()` back to `true` during shutdown.
        MCP_BRIDGE_STOPPING.store(true, std::sync::atomic::Ordering::Release);
        if let Some((port, token)) = mcp_daemon_endpoint() {
            let _ = loopback_http_json(
                port,
                "POST",
                "/api/desktop/disconnect",
                token.as_deref(),
                Some(&serde_json::json!({})),
                std::time::Duration::from_millis(250),
            );
        }
    }
}

fn finish_quit() {
    // Devices must not keep moving after the window is gone.
    funscript::shutdown();
    tray_app::remove_tray();
    // Let the background daemon immediately switch headless MCP tools and (on Windows) take over
    // the system tray icon without waiting for the bridge poll timeout.
    notify_daemon_desktop_disconnect();
    updates::install_on_exit();
    // Let a launch that arrived while quitting start the next process right away.
    rune::release_instance();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Mods, Runtime};

    const WINDOW: (f32, f32) = (1440.0, 900.0);

    #[test]
    fn unavailable_snapshot_tooling_cannot_open_a_second_library_window() {
        let parse = |args: &[&str], offscreen| {
            let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            LaunchMode::parse(&args, offscreen)
        };
        assert!(parse(&["--snap", "out.png", "--db", "catalog.db"], false).is_err());
        assert!(parse(&["--snap=out.png", "--scene=viewer"], false).is_err());
        assert_eq!(
            parse(&["--db", "catalog.db", "--minimized"], false),
            Ok(LaunchMode::Desktop)
        );
        assert_eq!(parse(&["--demo"], false), Ok(LaunchMode::Demo));
        assert_eq!(
            parse(&["--snap", "out.png", "--scene", "viewer"], true),
            Ok(LaunchMode::Demo)
        );
        assert_eq!(
            parse(&["--scene=viewer", "--snap=out.png"], true),
            Ok(LaunchMode::Demo)
        );
        assert_eq!(
            parse(&["--snap", "out.png"], true),
            Ok(LaunchMode::Offscreen)
        );
        assert_eq!(parse(&["--tree"], true), Ok(LaunchMode::Offscreen));
    }

    fn runtime(state: DesktopState) -> Runtime<DesktopState> {
        Runtime::new(state, view, WINDOW, Env::new(true, 2.0))
    }

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("{key} is presented and findable"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        // Handlers can land on the next frame's build; settle twice so `presented` reflects
        // the post-click tree.
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
    }

    fn double_click(rt: &mut Runtime<DesktopState>, key: &str) {
        click(rt, key);
        rt.frame(1.0 / 60.0);
        click(rt, key);
    }

    /// Whether `key` is mounted in the current tree and not playing an exit transition.
    fn live(rt: &Runtime<DesktopState>, key: &str) -> bool {
        rt.elements()
            .into_iter()
            .any(|element| element.key.as_deref() == Some(key) && !element.exiting)
    }

    fn rect(rt: &Runtime<DesktopState>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key) && !element.exiting)
            .unwrap_or_else(|| panic!("{key} is mounted"))
            .rect
    }

    fn bounds_of(rt: &Runtime<DesktopState>, key: &str) -> [f32; 4] {
        rt.presented(key)
            .unwrap_or_else(|| panic!("missing {key}"))
            .0
    }

    const DESIGN_SIZES: [(f32, f32); 3] = [(960.0, 640.0), (1100.0, 800.0), WINDOW];

    fn design_frame(state: DesktopState, size: (f32, f32)) -> Runtime<DesktopState> {
        let mut rt = Runtime::new(state, view, size, Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.5);
        rt
    }

    fn inside(outer: [f32; 4], inner: [f32; 4], label: &str) {
        assert!(
            inner[2] > 0.0
                && inner[3] > 0.0
                && inner[0] >= outer[0] - 1.0
                && inner[1] >= outer[1] - 1.0
                && inner[0] + inner[2] <= outer[0] + outer[2] + 1.0
                && inner[1] + inner[3] <= outer[1] + outer[3] + 1.0,
            "{label}: {inner:?} outside {outer:?}",
        );
    }

    #[test]
    fn creator_controls_are_unique_and_latest_ignores_folder_edits() {
        for size in DESIGN_SIZES {
            let mut state = DesktopState::default();
            scene_creator_library(&mut state);
            let last = state.folders.last_mut().unwrap();
            last.modified_at_ms = DEMO_NOW_MS + 1;
            let latest = FolderId(100); // December, even after editing January’s folder.
            state.touch_folder_tree();
            let mut rt = design_frame(state, size);
            let strip = bounds_of(&rt, "creator-strip");
            assert!(grid::active_columns(&rt.state) >= 5);
            inside(
                bounds_of(&rt, "grid-canvas"),
                bounds_of(&rt, "set-title-109"),
                "second row",
            );
            let mut end = strip[0];
            for key in [
                "creator-portrait",
                "creator-name",
                "creator-latest",
                "creator-unseen",
            ] {
                let rect = bounds_of(&rt, key);
                inside(strip, rect, key);
                assert!(rect[0] >= end - 0.5, "{key} {size:?}");
                end = rect[0] + rect[2];
            }
            assert!(rt.presented("header-unseen").is_none());
            click(&mut rt, "creator-unseen-filter");
            assert!(rt.state.filter.unseen_only);
            click(&mut rt, "creator-unseen-filter");
            assert!(!rt.state.filter.unseen_only);
            click(&mut rt, "creator-latest");
            assert_eq!(rt.state.active_folder, Some(latest));
        }
    }

    #[test]
    fn live_folder_strip_counts_unseen_items_once_across_sibling_sets() {
        let (mut state, dir) = live_shell("creator-strip");
        let lib = state.live_library.clone().unwrap();
        state.open_folder_generic(FolderId(2));
        let (wake, ready) = std::sync::mpsc::channel();
        state.waker = Some(Arc::new(move || {
            let _ = wake.send(());
        }));
        let refresh = |state: &mut DesktopState| {
            assert_eq!(state.poll_scope_summary(), None);
            ready
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
            state.drain_aux();
        };
        assert!(
            state.poll_scope_summary().is_some(),
            "retry a cold catalogue"
        );
        crate::library::tests::install_catalog(&lib);
        refresh(&mut state);
        // Items 2..=7. The video belongs to both sibling sets. Item 7 is newest.
        let initial = state::ScopeSummary {
            folder: FolderId(2),
            items: 6,
            unseen: 6,
            latest: Some(FolderId(9)),
        };
        assert_eq!(state.scope_summary, Some(initial));
        // A stale worker response and an unavailable catalogue must not erase
        // either value. No new list query is issued after the catalogue warms.
        let key = state.scope_request.unwrap();
        state
            .aux_inbox
            .lock()
            .unwrap()
            .push(state::AuxDelivery::Scope { key, summary: None });
        state.drain_aux();
        lib.drop_catalog();
        assert!(state.poll_scope_summary().is_some());
        assert_eq!(state.scope_summary, Some(initial));
        lib.set_seen(ItemId(6), true).unwrap();
        crate::library::tests::install_catalog(&lib);
        refresh(&mut state);
        assert_eq!(
            state.scope_summary,
            Some(state::ScopeSummary {
                unseen: 5,
                ..initial
            })
        );
        lib.batch_set_seen(&[ItemId(7)], true).unwrap();
        refresh(&mut state);
        assert_eq!(
            state.scope_summary,
            Some(state::ScopeSummary {
                unseen: 4,
                ..initial
            })
        );
        lib.batch_move_to_trash(&[ItemId(6), ItemId(7)], DEMO_NOW_MS)
            .unwrap();
        refresh(&mut state);
        assert_eq!(
            state.scope_summary,
            Some(state::ScopeSummary {
                items: 4,
                unseen: 4,
                latest: Some(FolderId(3)),
                ..initial
            })
        );
        let rt = design_frame(state, (960.0, 640.0));
        inside(
            bounds_of(&rt, "grid-canvas"),
            bounds_of(&rt, "creator-strip"),
            "live strip",
        );
        assert!(rt.presented("header-unseen").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn viewer_transform_menu_fits_and_exposes_all_five_commands() {
        for size in DESIGN_SIZES {
            let mut state = DesktopState::default();
            scene_photo_viewer(&mut state);
            let mut rt = design_frame(state, size);
            assert!(rt.presented("viewer-rotate").is_none());
            click(&mut rt, "viewer-transform");
            rt.frame(0.5);
            let menu = bounds_of(&rt, "viewer-transform-popover");
            inside([0.0, 0.0, size.0, size.1], menu, "transform");
            for key in [
                "viewer-rotate-left",
                "viewer-rotate",
                "viewer-flip",
                "viewer-flip-v",
                "viewer-crop",
            ] {
                inside(menu, bounds_of(&rt, key), key);
            }
        }
    }

    #[test]
    fn desktop_contact_sheet_keeps_one_stepper_clear_of_all_rows() {
        for size in DESIGN_SIZES {
            for preset in [
                state::ThemePreset::ObsidianStudio,
                state::ThemePreset::MuseumAlabaster,
                state::ThemePreset::OledMidnight,
            ] {
                for scene in ["creator-library", "photo-set", "set", "list", "multiselect"] {
                    let mut s = DesktopState::default();
                    let (_, setup) = DEMO_SCENES.iter().find(|(key, _)| *key == scene).unwrap();
                    setup(&mut s);
                    s.dark = preset.is_dark();
                    s.prefs.theme_preset = preset;
                    let mut rt = design_frame(s, size);
                    let r = |key| bounds_of(&rt, key);
                    let canvas = r("grid-canvas");
                    let nav = r("creator-nav");
                    assert!(nav[1] + nav[3] <= r("grid-body")[1] + 0.5);
                    assert!(rt.presented("neighbour-100").is_none());
                    assert!(rt.presented("floating-island-wrap").is_none());
                    let compact = size.1 < 700.0 || scene == "creator-library";
                    assert_eq!(rt.presented("collection-heading").is_none(), compact);
                    let band = r(if compact {
                        "header-toolbar"
                    } else {
                        "collection-heading"
                    });
                    inside(band, nav, "stepper");
                    let title = r(if compact {
                        "header-title"
                    } else {
                        "collection-title"
                    });
                    assert!(
                        title[0] + title[2] <= nav[0] + 0.5,
                        "{scene} {title:?} {nav:?}"
                    );
                    if compact {
                        assert!(nav[0] + nav[2] <= r("header-search")[0] + 0.5);
                        inside(band, r("header-inspector"), "inspector");
                    } else {
                        assert!(rt.presented("collection-unseen").is_none());
                        assert!(band[3] <= 42.0);
                    }
                    let footer = r("grid-status-bar");
                    assert!(canvas[1] + canvas[3] <= footer[1] + 0.5);
                    if scene == "multiselect" {
                        inside(footer, r("selection-island"), "batch commands");
                        inside(footer, r("selection-island-clear"), "last button");
                        inside(canvas, r("item-pill-duration-5"), "video duration");
                        assert!(!rects_overlap(
                            r("item-pill-duration-5"),
                            r("selection-island")
                        ));
                        rt.state.clear_selection();
                        rt.invalidate();
                        rt.frame(0.5);
                        assert_eq!(canvas, bounds_of(&rt, "grid-canvas"));
                    } else if scene == "creator-library" {
                        if size.0 == 1440.0 {
                            for index in 100..112 {
                                inside(
                                    canvas,
                                    bounds_of(&rt, &format!("set-title-{index}")),
                                    "set name",
                                );
                            }
                            let strip = r("creator-strip");
                            inside(strip, r("creator-latest"), "latest set");
                            inside(strip, r("creator-unseen"), "unseen toggle");
                            assert!(rt.presented("header-unseen").is_none());
                            assert_eq!(grid::active_columns(&rt.state), 6);
                            assert_eq!(r("set-cover-100")[1], r("set-cover-105")[1]);
                            assert!(r("set-cover-106")[1] > r("set-cover-105")[1]);
                        }
                        inside(r("set-cover-100"), r("set-unseen-100"), "unseen badge");
                        assert!(rt.presented("set-unseen-101").is_none());
                    } else if scene == "photo-set" {
                        let first = r("item-cover-0");
                        if !compact {
                            assert!((title[0] - first[0]).abs() < 1.0);
                        }
                        for key in ["item-caption-name-0", "item-caption-meta-0"] {
                            assert!((r(key)[0] - first[0]).abs() < 1.0, "{key} at {size:?}");
                            inside(r("item-card-0"), r(key), key);
                        }
                        assert!(r("stage")[3] <= 232.0);
                        assert!(r("tags-head")[1] < r("notes-head")[1]);
                        click(&mut rt, "creator-nav-next");
                        assert_eq!(rt.state.active_folder, Some(FolderId(101)));
                        assert!(rt.state.multi_selection.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn library_controls_stay_put_when_a_folder_opens() {
        for size in DESIGN_SIZES {
            for collapsed in [false, true] {
                let mut s = demo_state(true, ActiveView::AllItems);
                s.sidebar_collapsed = collapsed;
                s.inspector_open = false;
                let mut rt = design_frame(s, size);
                let keys = ["header-settings", "header-quick-switcher", "header-plugins"];
                let before = keys.map(|k| rt.presented(k).map(|p| p.0));
                rt.state.active_folder = Some(FolderId(1));
                rt.state.active_view = ActiveView::SetDetail;
                rt.invalidate();
                rt.frame(0.5);
                assert_eq!(before, keys.map(|k| rt.presented(k).map(|p| p.0)));
                if !collapsed {
                    assert!(before.iter().all(Option::is_none));
                }
            }
        }
    }

    #[test]
    fn docked_video_keeps_play_clear_of_the_transport() {
        for size in DESIGN_SIZES {
            let mut s = DesktopState::default();
            scene_viewer_pane_video(&mut s);
            let rt = design_frame(s, size);
            let dock = bounds_of(&rt, "viewer-transport-capsule");
            let stage = bounds_of(&rt, "viewer-video-stage");
            inside(stage, dock, "transport");
            inside(dock, bounds_of(&rt, "viewer-play"), "play command");
            if let Some((play, _)) = rt.presented("viewer-video-center-play") {
                inside(stage, play, "play indicator");
                assert!(
                    play[1] + play[3] + 6.0 <= dock[1],
                    "{size:?} {play:?} {dock:?}"
                );
            }
        }
    }

    #[test]
    fn detached_viewer_respects_reduced_motion_and_custom_light_accent() {
        let mut state = DesktopState::default();
        scene_photo_viewer(&mut state);
        state.dark = false;
        state.viewer_detached = true;
        state.viewer_open = false;
        state.prefs.accent_hex = "#99eecc".into();
        let mut rt = Runtime::new(
            state,
            viewer::detached_viewer_view,
            WINDOW,
            Env::new(false, 1.0),
        );
        rt.set_system_reduced_motion(true);
        rt.frame(0.0);
        rt.state.viewer_slideshow_menu_open = true;
        rt.invalidate();
        rt.frame(0.0);
        let (_, alpha) = rt.presented("slideshow-start-stop-btn").unwrap();
        assert!(alpha >= 0.99);
        rt.frame(0.5); // Allow the independent hover colour to settle.
        let fill = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("viewer-slideshow-options"))
            .unwrap()
            .fill;
        assert_eq!(fill, theme::rgba(153, 238, 204, 0.18));
    }

    #[test]
    fn desktop_projection_separates_title_tools_and_active_frame() {
        for size in DESIGN_SIZES {
            let mut s = DesktopState::default();
            scene_photo_viewer(&mut s);
            let rt = design_frame(s, size);
            let r = |key| bounds_of(&rt, key);
            let top = r("viewer-top-bar");
            for key in [
                "viewer-title",
                "viewer-meta",
                "viewer-actions",
                "viewer-zoom-group",
            ] {
                inside(top, r(key), key);
            }
            let title = r("viewer-title");
            assert!(title[0] + title[2] <= r("viewer-actions")[0] + 0.5);
            assert!(title[1] + title[3] <= r("viewer-meta")[1] + 0.5);
            let film = r("viewer-filmstrip");
            let frame = r("filmstrip-3");
            inside(film, frame, "active frame");
            inside(frame, r("filmstrip-current"), "position");
            let stage = r("viewer-media-stage");
            assert_eq!(stage, [0.0, 0.0, size.0, size.1]);
            inside(stage, top, "top overlay");
            inside(stage, film, "filmstrip overlay");
            let photo = r("viewer-media");
            inside(stage, photo, "fitted photo");
            assert!((photo[2] - size.0).abs() < 0.5 || (photo[3] - size.1).abs() < 0.5);
        }
    }

    #[test]
    fn empty_library_offers_import_only_when_writable() {
        for read_only in [false, true] {
            let state = DesktopState {
                active_view: ActiveView::AllItems,
                prefs: state::DesktopPreferences {
                    read_only_mode: read_only,
                    ..Default::default()
                },
                ..DesktopState::default()
            };
            let rt = design_frame(state, DESIGN_SIZES[0]);
            assert_eq!(rt.presented("empty-import").is_some(), !read_only);
            if !read_only {
                inside(
                    bounds_of(&rt, "grid-canvas"),
                    bounds_of(&rt, "empty-import"),
                    "import",
                );
            }
        }
    }

    #[test]
    fn reduced_motion_keeps_launch_static_and_switcher_interruptible() {
        let mut state = DesktopState::default();
        scene_library_switching(&mut state);
        let mut rt = Runtime::new(state, view, DESIGN_SIZES[0], Env::new(true, 1.0));
        rt.set_system_reduced_motion(true);
        rt.frame(0.0);
        assert!(rt.presented("library-preparing-spinner").is_some());
        assert!(!rt.frame(0.25), "the launch spinner should be still");

        let mut rt = design_frame(demo_state(true, ActiveView::SetDetail), DESIGN_SIZES[0]);
        rt.set_system_reduced_motion(true);
        for _ in 0..2 {
            rt.state
                .open_quick_switcher(quick_switcher::SwitcherTab::Folders);
            rt.invalidate();
            rt.frame(0.0);
            let (rect, alpha) = rt.presented("quick-switcher-panel").unwrap();
            assert!(
                alpha >= 0.99,
                "panel should appear immediately, alpha {alpha}"
            );
            inside([0.0, 0.0, 960.0, 640.0], rect, "switcher");
            rt.state.close_quick_switcher();
            rt.invalidate();
            rt.frame(0.0);
            assert!(!live(&rt, "quick-switcher-panel"));
        }
    }

    #[test]
    fn desktop_opening_and_recovery_actions_fit_with_a_queued_library() {
        for size in DESIGN_SIZES {
            let mut state = DesktopState::default();
            scene_library_switching(&mut state);
            let rt = design_frame(state, size);
            let card = bounds_of(&rt, "library-preparing-card");
            inside([0.0, 0.0, size.0, size.1], card, "switching");
            inside(card, bounds_of(&rt, "library-preparing-next"), "queued");
            let mut state = DesktopState::default();
            scene_library_open_failed(&mut state);
            let (lib, dir) = library::tests::seeded_library("recovery-geometry");
            state.live_library = Some(Arc::new(lib));
            state.library_preparing.as_mut().unwrap().switching = true;
            let rt = design_frame(state, size);
            let card = bounds_of(&rt, "library-preparing-card");
            inside([0.0, 0.0, size.0, size.1], card, "recovery");
            for key in [
                "library-preparing-back",
                "library-preparing-retry",
                "library-preparing-open",
                "library-preparing-adopt",
            ] {
                inside(card, bounds_of(&rt, key), key);
            }
            drop(rt);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn desktop_bands_columns_and_toasts_share_the_visible_panel() {
        for size in DESIGN_SIZES {
            for pane in [false, true] {
                let mut s = demo_state(true, ActiveView::SetDetail);
                s.viewer_pane_open = pane;
                s.status_toast = Some("A long library path / 写真 / ".repeat(20));
                let rt = design_frame(s, size);
                let r = |key| bounds_of(&rt, key);
                let main = r("main-panel");
                let toolbar = r("header-toolbar");
                let footer = r("grid-status-bar");
                let actual = main_panel_span(&rt.state, size.0);
                assert!((actual.0 - main[0]).abs() <= 1.0 && (actual.1 - main[2]).abs() <= 1.0);
                assert!(main[2] >= 367.0, "{size:?}: {main:?}");
                for key in ["sidebar-brand", "inspector-header"] {
                    let band = r(key);
                    assert!(
                        (band[1] - toolbar[1]).abs() <= 1.0,
                        "{key}: {band:?} vs {toolbar:?}"
                    );
                    assert_eq!(band[3], toolbar[3]);
                }
                assert!((r("sidebar-footer")[1] - footer[1]).abs() <= 1.0);
                for key in [
                    "grid-status-bar",
                    "header-toolbar",
                    "creator-nav",
                    "status-toast",
                ] {
                    inside(main, r(key), key);
                }
                inside(r("status-toast"), r("status-toast-dismiss"), "dismiss");
                let mut end = toolbar[0];
                for key in [
                    "header-nav",
                    "header-breadcrumb",
                    "header-search",
                    "header-right",
                ] {
                    if key == "header-nav" && size.1 < 700.0 && main[2] < 520.0 {
                        assert!(rt.presented(key).is_none(), "history yields to the title");
                        inside(toolbar, r("creator-nav"), "sibling buttons");
                        assert!(r("header-title")[2] >= 95.5);
                        continue;
                    }
                    let item = r(key);
                    inside(toolbar, item, key);
                    assert!(
                        item[0] >= end - 1.0,
                        "{size:?}: {key} starts at {} before {end}",
                        item[0]
                    );
                    assert!((item[1] + item[3] / 2.0 - toolbar[1] - toolbar[3] / 2.0).abs() <= 1.0);
                    end = item[0] + item[2];
                }
                let info = r("inspector");
                assert!(info[0] >= main[0] + main[2]);
                if pane {
                    let viewer = r("viewer-pane");
                    inside([0.0, 0.0, size.0, size.1], viewer, "viewer pane");
                    inside(viewer, r("viewer-pane-close"), "pane close");
                    if size.0 < WINDOW.0 {
                        assert_eq!(info[0], viewer[0]);
                        assert_eq!(info[2], viewer[2]);
                        assert!(info[1] + info[3] <= viewer[1] + 1.0);
                    } else {
                        assert!(viewer[0] + viewer[2] <= info[0]);
                    }
                }
            }
        }
    }

    #[test]
    fn desktop_compact_docks_clear_native_captions_and_leave_room_for_input() {
        for size in DESIGN_SIZES {
            for (split, threads) in [(false, false), (true, false), (true, true)] {
                let mut s = demo_state(true, ActiveView::SetDetail);
                s.inspector_open = split;
                s.assistant_open = split;
                s.assistant_threads_open = threads;
                s.right_studio_split = split;
                s.viewer_pane_open = true;
                s.viewer_pane_width = 320.0;
                let mut rt = Runtime::new(s, view, size, Env::new(true, 1.0));
                let mut insets = rune::ChromeInsets::default();
                insets.trailing = 138.0;
                insets.height = 40.0;
                rt.set_chrome_insets(insets);
                rt.frame(0.0);
                rt.frame(0.5);
                let r = |key| bounds_of(&rt, key);
                let pane = r("viewer-pane");
                for key in ["viewer-pane-stage", "viewer-pane-close", "viewer-pane-prev"] {
                    let item = r(key);
                    inside(pane, item, key);
                    assert!(
                        item[1] >= insets.height || item[0] + item[2] <= size.0 - insets.trailing,
                        "{key} under captions at {size:?}: {item:?}"
                    );
                }
                if split {
                    let assistant = r("assistant");
                    let info = r("inspector");
                    let input = r("assistant-composer");
                    let body = r(if threads {
                        "assistant-threads-panel"
                    } else {
                        "assistant-transcript"
                    });
                    inside(assistant, input, "prompt");
                    inside(assistant, body, "conversation");
                    assert!(body[1] + body[3] <= input[1] + 1.0);
                    assert!(assistant[1] + assistant[3] <= info[1] + 1.0);
                    assert!(info[1] + info[3] <= pane[1] + 1.0);
                }
            }
        }
    }

    #[test]
    fn held_plugin_commands_expire_without_late_side_effects() {
        let now = std::time::Instant::now();
        let cmd = PendingMcpCommand {
            id: "held".into(),
            deadline: now + PLUGIN_REQUEST_BUDGET,
            raw_action: serde_json::json!({"type":"manage_plugin"}),
        };
        assert_eq!(cmd.id, "held");
        assert!(cmd.waiting_for_plugins(false, now));
        assert!(!cmd.waiting_for_plugins(true, now));
        assert!(!cmd.waiting_for_plugins(false, cmd.deadline));
        assert!(
            cmd.deadline_error(false, cmd.deadline)
                .unwrap()
                .contains("discovery")
        );
        assert!(
            !cmd.deadline_error(true, cmd.deadline)
                .unwrap()
                .contains("discovery")
        );
        let read = PendingMcpCommand {
            id: "state".into(),
            deadline: cmd.deadline,
            raw_action: serde_json::json!({"type":"get_app_state"}),
        };
        assert!(read.deadline_error(false, read.deadline).is_some());
        assert!(read.deadline_error(true, read.deadline).is_none());
        let other = PendingMcpCommand {
            raw_action: serde_json::json!({"type":"navigate"}),
            ..cmd
        };
        assert!(!other.waiting_for_plugins(false, now));
        assert!(other.deadline_error(false, other.deadline).is_none());
    }

    #[test]
    fn creator_path_shows_its_parent_at_1100_without_a_pane() {
        let mut state = DesktopState::default();
        scene_creator_library(&mut state);
        let rt = design_frame(state, (1100.0, 800.0));
        let mut edge = 0.0;
        for key in [
            "header-crumb-root",
            "header-crumb-1",
            "header-title",
            "creator-nav",
            "header-search",
            "header-right",
        ] {
            let rect = bounds_of(&rt, key);
            assert!(rect[0] >= edge - 0.5, "{key} {rect:?} after {edge}");
            edge = rect[0] + rect[2];
        }
        assert!(rt.presented("header-crumb-more").is_none());
        assert!(bounds_of(&rt, "header-title")[2] >= 95.5);
        assert!(edge <= 1100.0);
    }

    #[test]
    fn every_scene_clears_three_windows_caption_buttons_at_minimum_width() {
        let size = (960.0, 640.0);
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = 138.0;
        insets.height = 42.0;
        for_each_scene(|scene, state| {
            let mut rt = Runtime::new(state, view, size, Env::new(true, 1.0));
            rt.set_chrome_insets(insets);
            rt.frame(0.0);
            rt.frame(0.5);
            assert_finite_layout(&rt, scene);
            if rt.presented("header-toolbar").is_some() && !rt.state.search_focused {
                assert!(
                    rt.presented("header-title").is_some(),
                    "{scene}: missing title"
                );
            }
            let mut edge = 0.0;
            for key in [
                "header-nav",
                "header-title",
                "creator-nav",
                "header-search",
                "header-right",
            ] {
                let Some((rect, _)) = rt.presented(key) else {
                    continue;
                };
                if key == "header-title" {
                    assert!(rect[2] >= 95.5, "{scene} {rect:?}");
                }
                assert!(rect[0] >= edge - 0.5, "{scene} {key} {rect:?} after {edge}");
                edge = rect[0] + rect[2];
                assert!(
                    edge <= size.0 - insets.trailing + 0.5,
                    "{scene} {key} {rect:?}"
                );
            }
            for key in [
                "viewer-zoom-group",
                "inspector-close",
                "viewer-pane-close",
                "header-always-on-top",
            ] {
                if let Some((r, _)) = rt.presented(key) {
                    assert!(
                        r[1] >= insets.height || r[0] + r[2] <= size.0 - insets.trailing + 0.5,
                        "{scene} {key} {r:?}"
                    );
                }
            }
        });
    }

    #[test]
    fn heading_reveal_and_resize_keep_one_complete_stepper() {
        let mut s = DesktopState::default();
        scene_list(&mut s);
        let mut rt = design_frame(s, (1100.0, 800.0));
        rt.state.set_scroll_px(125.0);
        rt.invalidate();
        rt.frame(0.5);
        for (height, expected) in [(680.0, 83.0), (800.0, 125.0)] {
            rt.set_viewport((1100.0, height), 1.0);
            rt.frame(0.5);
            assert!((rt.state.scroll_px() - expected).abs() < 0.1, "{height}");
            inside(
                bounds_of(&rt, "header-toolbar"),
                bounds_of(&rt, "creator-nav"),
                "compact",
            );
        }
        for scroll in [125.0, 34.0] {
            rt.state.set_scroll_px(scroll);
            rt.state.scroll_to_index(0);
            rt.invalidate();
            rt.frame(0.5);
            assert_eq!(rt.state.scroll_px(), 0.0);
            inside(
                bounds_of(&rt, "heading-row"),
                bounds_of(&rt, "creator-nav"),
                "full",
            );
        }
        rt.state.set_scroll_px(125.0);
        rt.state.viewport.viewport_height = 100_000.0;
        rt.invalidate();
        rt.frame(0.5);
        assert_eq!(rt.state.scroll_px(), 0.0);
        inside(
            bounds_of(&rt, "heading-row"),
            bounds_of(&rt, "creator-nav"),
            "clamped",
        );
    }

    #[test]
    fn short_windows_reserve_a_readable_folder_title() {
        for scene in [
            "viewer-pane",
            "viewer-pane-video",
            "app-menu-edit",
            "assistant",
            "set",
            "photo-set",
        ] {
            let mut s = DesktopState::default();
            DEMO_SCENES.iter().find(|(key, _)| *key == scene).unwrap().1(&mut s);
            let rt = design_frame(s, (960.0, 640.0));
            let title = bounds_of(&rt, "header-title");
            let nav = bounds_of(&rt, "creator-nav");
            let search = bounds_of(&rt, "header-search");
            assert!(title[2] >= 95.5, "{scene} {title:?}");
            assert!(title[0] + title[2] <= nav[0] + 0.5);
            assert!(nav[0] + nav[2] <= search[0] + 0.5);
            inside(
                bounds_of(&rt, "header-toolbar"),
                bounds_of(&rt, "header-inspector"),
                scene,
            );
        }
    }

    #[test]
    fn the_heading_and_first_row_scroll_pixel_for_pixel() {
        for mode in [
            LayoutMode::List,
            LayoutMode::Grid,
            LayoutMode::Justified,
            LayoutMode::Masonry,
        ] {
            let mut s = DesktopState::default();
            scene_set(&mut s);
            s.layout_mode = mode;
            let mut rt = design_frame(s, (1100.0, 800.0));
            let (x, y) = rt.find("grid-body").unwrap();
            let first = bounds_of(&rt, "item-card-0")[1];
            let initial_max = rt.state.scroll_geom.borrow().as_ref().unwrap().max_scroll();
            assert!(initial_max > 45.0);
            for step in [1.0, 10.0, 29.0, 2.0, 3.0] {
                let prev = rt.state.scroll_px();
                rt.wheel_event(rune::WheelEvent::new(0.0, -step).at(x, y));
                rt.frame(0.1);
                rt.frame(0.5);
                let scroll = rt.state.scroll_px();
                let actual = bounds_of(&rt, "item-card-0")[1];
                assert!(
                    (scroll - prev - f64::from(step)).abs() < 0.1,
                    "{mode:?} {scroll} {prev} {step}"
                );
                assert!(
                    (first - actual - scroll as f32).abs() < 1.1,
                    "{mode:?} {first} {actual} {scroll}"
                );
                assert_eq!(rt.presented("collection-heading").is_some(), scroll < 42.0);
                assert_eq!(
                    rt.state.scroll_geom.borrow().as_ref().unwrap().max_scroll(),
                    initial_max
                );
            }
        }
    }

    #[test]
    fn small_overflows_scroll_monotonically_to_the_last_row() {
        let list = |height| {
            let mut s = DesktopState::default();
            scene_list(&mut s);
            design_frame(s, (1100.0, height))
        };
        let base = list(800.0);
        let fit = 800.0
            + base
                .state
                .scroll_geom
                .borrow()
                .as_ref()
                .unwrap()
                .max_scroll() as f32;
        for overflow in [10.0, 20.0, 40.0, 42.0, 50.0, 60.0, 70.0] {
            let mut rt = list(fit - overflow);
            let (x, y) = rt.find("grid-body").unwrap();
            let last = format!("grid-row-{}", rt.state.viewport.total_rows() - 1);
            let mut previous = bounds_of(&rt, &last)[1];
            for step in 1..=4 {
                rt.wheel_event(rune::WheelEvent::new(0.0, -40.0).at(x, y));
                rt.frame(0.1);
                rt.frame(0.5);
                let scroll = rt.state.scroll_px() as f32;
                let now = bounds_of(&rt, &last)[1];
                assert!(
                    now <= previous + 0.5,
                    "overflow {overflow}: {previous} → {now}"
                );
                assert!(
                    (scroll - (40.0 * step as f32).min(overflow)).abs() <= 0.5,
                    "overflow {overflow}, step {step}: {scroll}"
                );
                previous = now;
            }
            inside(
                bounds_of(&rt, "grid-canvas"),
                bounds_of(&rt, &last),
                "last row",
            );
        }
    }

    #[test]
    fn desktop_final_list_row_clears_footer_after_the_heading_collapses() {
        for size in DESIGN_SIZES {
            let mut s = DesktopState::default();
            scene_list(&mut s);
            let mut rt = design_frame(s, size);
            let (x, y) = rt.find("grid-body").unwrap();
            rt.wheel_event(rune::WheelEvent::new(0.0, -100_000.0).at(x, y));
            rt.frame(0.1);
            rt.frame(0.5);
            let final_row = rt.state.viewport.total_rows() - 1;
            let last = bounds_of(&rt, &format!("grid-row-{final_row}"));
            let nav = bounds_of(&rt, "creator-nav");
            assert!(!live(&rt, "collection-heading"));
            inside(bounds_of(&rt, "header-toolbar"), nav, "compact stepper");
            inside(bounds_of(&rt, "grid-canvas"), last, "final row");
            rt.state.multi_selection.extend([ItemId(1), ItemId(2)]);
            rt.invalidate();
            rt.frame(0.5);
            inside(
                bounds_of(&rt, "grid-status-bar"),
                bounds_of(&rt, "selection-island"),
                "batch",
            );
            assert_eq!(last, bounds_of(&rt, &format!("grid-row-{final_row}")));
        }
    }

    #[test]
    fn desktop_overlays_keep_their_actions_and_content_in_separate_bands() {
        for size in DESIGN_SIZES {
            for (scene, panel, bands) in [
                (
                    "actions-editor",
                    "actions-panel",
                    &[
                        "actions-header",
                        "actions-scroll",
                        "actions-add-strip",
                        "actions-footer",
                    ][..],
                ),
                (
                    "pairing",
                    "pairing-modal",
                    &["pairing-header", "pairing-scroll", "pairing-actions"],
                ),
                (
                    "quick-switcher-filter",
                    "quick-switcher-panel",
                    &[
                        "quick-switcher-search",
                        "quick-switcher-list-wrap",
                        "quick-switcher-footer",
                    ],
                ),
                (
                    "quick-switcher-tags",
                    "quick-switcher-panel",
                    &[
                        "quick-switcher-chips",
                        "quick-switcher-list-wrap",
                        "quick-switcher-footer",
                    ],
                ),
                (
                    "palette",
                    "command-palette-panel",
                    &["palette-input-wrap", "palette-results", "palette-footer"],
                ),
                (
                    "settings-general",
                    "settings-modal",
                    &["settings-header", "settings-scroll"],
                ),
                (
                    "library-open-failed",
                    "library-preparing-card",
                    &[
                        "library-preparing-stage",
                        "library-preparing-retry",
                        "library-preparing-open",
                        "library-preparing-adopt",
                    ],
                ),
                ("locked", "lock-card", &["lock-field-box", "lock-unlock"]),
                ("view-menu", "view-menu", &["view-layouts", "view-thumbs"]),
                (
                    "app-menu",
                    "app-menu",
                    &["app-menu-section-File", "app-menu-section-View"],
                ),
                ("filter-tags", "filter-popover", &["filter-header"]),
            ] {
                let mut s = DesktopState::default();
                let (_, setup) = DEMO_SCENES.iter().find(|(name, _)| *name == scene).unwrap();
                setup(&mut s);
                let rt = design_frame(s, size);
                let frame = bounds_of(&rt, panel);
                inside([0.0, 0.0, size.0, size.1], frame, panel);
                let mut bottom = frame[1];
                for key in bands {
                    let bounds = bounds_of(&rt, key);
                    inside(frame, bounds, key);
                    assert!(
                        bounds[1] >= bottom - 1.0,
                        "{key} overlaps previous band at {size:?}"
                    );
                    bottom = bounds[1] + bounds[3];
                }
                if scene == "view-menu" {
                    assert!(
                        rt.elements()
                            .iter()
                            .all(|e| e.key.as_deref() != Some("creator-nav") || !e.raised)
                    );
                }
                if scene == "app-menu" {
                    let flyout = bounds_of(&rt, "app-menu-flyout-View");
                    inside([0.0, 0.0, size.0, size.1], flyout, "View");
                    assert!(
                        flyout[0] >= frame[0] + frame[2],
                        "{flyout:?} overlaps {frame:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn desktop_lightbox_tools_and_transport_fit_their_stages() {
        for size in DESIGN_SIZES {
            for setup in [
                scene_viewer,
                scene_viewer_loupe,
                scene_viewer_video,
                scene_viewer_video_portrait,
                scene_viewer_crop,
            ] {
                let mut s = DesktopState::default();
                setup(&mut s);
                let rt = design_frame(s, size);
                let top = bounds_of(&rt, "viewer-top-bar");
                let mut end = top[0];
                for key in [
                    "viewer-close",
                    "viewer-title-group",
                    "viewer-actions",
                    "viewer-loupe-toggle",
                    "viewer-zoom-group",
                ] {
                    if let Some((r, _)) = rt.presented(key) {
                        inside(top, r, key);
                        assert!(r[0] >= end - 1.0, "{key} overlaps at {size:?}");
                        end = r[0] + r[2];
                    }
                }
                for key in ["viewer-transport-capsule", "crop-bar"] {
                    if let Some((r, _)) = rt.presented(key) {
                        inside(bounds_of(&rt, "viewer-stage"), r, key);
                        assert!(r[1] + r[3] <= bounds_of(&rt, "viewer-filmstrip")[1]);
                    }
                }
            }
        }
    }

    fn assert_finite_layout(rt: &Runtime<DesktopState>, scene: &str) {
        for element in rt.elements() {
            let [x, y, w, h] = element.rect;
            assert!(
                x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite(),
                "{scene}: {} has a non-finite rect {:?}",
                element.path,
                element.rect
            );
            assert!(
                w >= 0.0 && h >= 0.0,
                "{scene}: {} has a negative size {:?}",
                element.path,
                element.rect
            );
        }
    }

    fn key_event(key: Key, mods: Mods) -> KeyEvent {
        KeyEvent { key, mods }
    }

    /// Runs `check` in parallel across every `--snap` scene, constructing each scene's state on
    /// the worker thread that renders it so any thread-local viewer/scene state stays scoped.
    fn for_each_scene(check: impl Fn(&'static str, DesktopState) + Sync) {
        use rayon::prelude::*;
        DEMO_SCENES.par_iter().for_each(|&(name, apply)| {
            let _guard = plugins::TestPluginsGuard::clear();
            let mut state = DesktopState::default();
            apply(&mut state);
            check(name, state);
        });
    }

    #[test]
    fn the_plugins_button_runs_plugins_and_manage_reaches_settings() {
        let mut s = demo_state(true, ActiveView::SetDetail);
        let _guard =
            plugins::TestPluginsGuard::install_and_enable(&mut s, &[autotagger::PLUGIN_ID]);
        let mut rt = runtime(s);
        rt.frame(0.0);
        // The expanded sidebar's pill opens the popover, with the Autotagger listed.
        click(&mut rt, "sidebar-plugins");
        assert!(rt.state.runner_popover_open);
        assert!(!rt.state.settings_open);
        assert!(rt.presented("runner-popover").is_some());
        assert!(rt.presented("runner-plugin-wd3-auto-tagger").is_some());
        // The same pill closes it again.
        rt.update(|s, _| s.toggle_runner_popover());
        rt.frame(0.0);
        assert!(!rt.state.runner_popover_open);
        // A plugin row opens its panel; closing it leaves nothing open.
        rt.update(|s, _| s.toggle_runner_popover());
        rt.frame(0.0);
        click(&mut rt, "runner-plugin-wd3-auto-tagger");
        assert_eq!(rt.state.runner_panel.as_deref(), Some("wd3-auto-tagger"));
        assert!(!rt.state.runner_popover_open);
        assert!(rt.presented("runner-panel").is_some());
        assert!(rt.presented("tagger-tabs").is_some());
        // Only one overlay at a time: opening Settings closes the panel.
        rt.update(|s, _| s.open_settings(crate::state::SettingsTab::General));
        rt.frame(0.0);
        rt.update(|s, _| {
            s.arbitrate_overlays();
        });
        assert!(
            rt.state.open_overlays().len() <= 1,
            "{:?}",
            rt.state.open_overlays()
        );
        click(&mut rt, "settings-close");
        rt.update(|s, _| s.close_runner_panel());
        // "Manage plugins…" opens Settings → Plugins and closes the popover.
        rt.update(|s, _| s.toggle_runner_popover());
        rt.frame(0.0);
        click(&mut rt, "runner-manage");
        assert!(rt.state.settings_open);
        assert_eq!(rt.state.settings_tab, crate::state::SettingsTab::Plugins);
        assert!(!rt.state.runner_popover_open);
    }

    #[test]
    fn device_form_lives_in_the_enabled_plugin_and_never_under_general_settings() {
        let mut s = demo_state(true, ActiveView::SetDetail);
        let _guard = plugins::TestPluginsGuard::install_and_enable(
            &mut s,
            &[funscript::PLUGIN_ID, autotagger::PLUGIN_ID],
        );
        let mut rt = keyed_runtime(s);
        click(&mut rt, "sidebar-plugins");
        click(&mut rt, "runner-plugin-funscript");
        rt.update(|s, _| s.funscript_ui.fill(Default::default()));
        rt.frame(0.0);
        assert_eq!(rt.state.runner_panel.as_deref(), Some(funscript::PLUGIN_ID));
        assert!(rt.presented("set-funscript-key").is_some());
        assert!(rt.presented("set-funscript-app-id").is_some());
        assert!(rt.presented("set-funscript-url").is_some());
        assert!(rt.presented("set-funscript-latency").is_some());
        assert!(!rt.state.settings_open);
        rt.update(|s, tx| {
            s.funscript_ui.latency.replace_text("invalid");
            tx.scroll_into_view("set-funscript-save");
        });
        rt.frame(0.0);
        rt.frame(0.6);
        click(&mut rt, "set-funscript-save");
        assert!(
            rt.presented("funscript-save-notice").is_some(),
            "save {:?}, panel {:?}",
            rt.presented("set-funscript-save"),
            rt.state.runner_panel
        );
        click(&mut rt, "runner-close");
        assert!(rt.state.runner_panel.is_none());
        rt.update(|s, _| s.open_settings(crate::state::SettingsTab::Plugins));
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(rt.presented("settings-funscript").is_none());
        assert!(rt.presented("set-funscript-key").is_none());
        rt.update(|s, _| {
            s.close_settings();
            plugins::set_plugin_enabled(s, funscript::PLUGIN_ID, false);
            s.toggle_runner_popover();
        });
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(rt.presented("runner-plugin-funscript").is_none());
        assert!(rt.presented("runner-plugin-wd3-auto-tagger").is_some());
    }

    #[test]
    fn viewer_inspector_setup_buttons_open_the_requested_settings_in_the_library() {
        use crate::state::SettingsTab;
        for (button, tab) in [
            ("ai-describe-setup", SettingsTab::AiModels),
            ("inspector-autotag-settings", SettingsTab::AutoTagging),
            ("inspector-autotag-run", SettingsTab::AutoTagging),
        ] {
            let mut s = demo_state(true, ActiveView::SetDetail);
            let _guard =
                plugins::TestPluginsGuard::install_and_enable(&mut s, &[autotagger::PLUGIN_ID]);
            let id = s.selected_item.unwrap();
            s.prefs.ai_models.default_vision = None;
            s.viewer_open = true;
            s.viewer_fullscreen = true;
            s.viewer_inspector_open = true;
            s.viewer_slideshow = true;
            s.viewer_loupe_active = true;
            let mut rt = keyed_runtime(s);
            rt.set_full_screen(true);
            rt.update(|_, tx| {
                tx.scroll_into_view(button);
                tx.instant();
            });
            rt.frame(0.0);
            rt.frame(0.5);
            click(&mut rt, button);
            rt.frame(0.5);
            assert!(!rt.state.viewer_open, "{button}");
            assert!(!rt.state.viewer_fullscreen && !rt.state.viewer_slideshow);
            assert!(!rt.state.viewer_loupe_active);
            assert_eq!(rt.state.selected_item, Some(id));
            assert!(rt.state.settings_open);
            assert_eq!(rt.state.settings_tab, tab);
            assert!(rt.presented("settings-scroll").is_some());
            if tab == SettingsTab::AiModels {
                assert_eq!(
                    rt.state.ai_ui.task_open,
                    Some(crate::ai_settings::AiTask::Vision)
                );
                assert!(rt.presented("set-ai-task-vision").is_some());
            }
        }
    }

    #[test]
    fn the_runner_panel_closes_with_its_close_button() {
        let mut s = demo_state(true, ActiveView::SetDetail);
        // With zero bundled plugins installed, opening the Autotagger runner panel is a no-op.
        s.open_runner_panel(autotagger::PLUGIN_ID);
        assert!(s.runner_panel.is_none());
        assert!(!s.tagger_panel.open);

        let _guard =
            plugins::TestPluginsGuard::install_and_enable(&mut s, &[autotagger::PLUGIN_ID]);
        let mut rt = runtime(s);
        rt.update(|s, _| s.open_runner_panel(autotagger::PLUGIN_ID));
        rt.frame(0.0);
        assert!(rt.presented("runner-panel").is_some());
        assert!(rt.presented("tagger-tabs").is_some());
        click(&mut rt, "runner-close");
        assert!(rt.state.runner_panel.is_none());
        assert!(!rt.state.tagger_panel.open);
    }

    #[test]
    fn all_scenes_render_cleanly_headless() {
        for_each_scene(|scene, state| {
            let mut rt = runtime(state);
            rt.frame(0.0);
            rt.frame(0.0);
            assert_finite_layout(&rt, scene);

            match scene {
                "sets" | "set" | "sets-light" | "set-light" | "creator-library" | "photo-set" => {
                    assert!(rt.presented("phoenix-shell").is_some(), "{scene}: shell");
                    assert!(rt.presented("sidebar").is_some(), "{scene}: sidebar");
                    assert!(rt.presented("main-panel").is_some(), "{scene}: panel");
                    assert!(rt.presented("grid-canvas").is_some(), "{scene}: grid");
                    assert!(rt.presented("header-bar").is_some(), "{scene}: header");
                }
                "assistant-llm" => {
                    assert!(rt.presented("assistant").is_some(), "drawer");
                    assert!(
                        rt.presented("assistant-streaming").is_some(),
                        "the live answer card"
                    );
                    assert!(
                        rt.presented("assistant-stop").is_some(),
                        "Stop replaces Send while answering"
                    );
                    assert!(
                        rt.presented("assistant-model-line").is_some(),
                        "who answers and what is sent"
                    );
                }
                "assistant-llm-error" => {
                    assert!(rt.presented("assistant").is_some(), "drawer");
                    assert!(
                        rt.presented("assistant-caption-confirm").is_some(),
                        "send-image confirmation"
                    );
                    assert!(rt.presented("assistant-caption-send").is_some());
                }
                "inspector-describe" | "inspector-describe-confirm" => {
                    assert!(
                        rt.presented("ai-describe").is_some(),
                        "{scene}: AI description block"
                    );
                }
                "assistant" => {
                    assert!(rt.presented("phoenix-shell").is_some());
                    assert!(rt.presented("assistant").is_some(), "drawer");
                    assert!(rt.presented("changeset-7").is_some(), "proposal card");
                    assert!(rt.presented("changeset-7-apply").is_some());
                    assert!(rt.presented("grid-canvas").is_some());
                }
                "viewer" | "photo-viewer" => {
                    assert!(rt.presented("viewer").is_some(), "full-bleed viewer");
                    assert!(!live(&rt, "phoenix-shell"));
                }
                "viewer-crop" => {
                    assert!(rt.presented("viewer").is_some(), "full-bleed viewer");
                    assert!(rt.presented("crop-overlay").is_some(), "crop box");
                    assert!(rt.presented("crop-bar").is_some(), "crop bar");
                }
                "viewer-transform" => {
                    assert!(rt.presented("viewer-transform-popover").is_some());
                    assert!(rt.presented("viewer-crop").is_some());
                }
                "viewer-edited" => {
                    assert!(rt.presented("viewer").is_some(), "full-bleed viewer");
                    assert!(rt.presented("viewer-edit-popover").is_some(), "tools menu");
                }
                "palette" => {
                    assert!(rt.presented("command-palette").is_some());
                    assert!(rt.presented("palette-input").is_some());
                }
                "settings-general"
                | "settings-storage"
                | "settings-appearance"
                | "settings-viewer"
                | "settings-autotag"
                | "settings-plugins"
                | "settings-mcp"
                | "settings-shortcuts"
                | "settings-light" => {
                    assert!(rt.presented("settings-modal").is_some(), "{scene}: modal");
                    assert!(rt.presented("settings-nav").is_some(), "{scene}: nav");
                    assert!(rt.presented("settings-right").is_some(), "{scene}: right");
                }
                "pairing" => {
                    assert!(rt.presented("pairing-body").is_some(), "{scene}: pairing");
                }
                "multiselect" => {
                    assert!(rt.presented("phoenix-shell").is_some());
                    assert!(rt.presented("grid-canvas").is_some());
                }
                "viewer-loupe" => {
                    assert!(rt.presented("viewer").is_some());
                    // No pointer in --snap: the lens sits deterministically at the stage centre.
                    let stage = rt.presented("viewer-media-stage").expect("stage").0;
                    let lens = rt
                        .presented("viewer-loupe-lens")
                        .expect("viewer-loupe lens")
                        .0;
                    let (sx, sy) = (stage[0] + stage[2] * 0.5, stage[1] + stage[3] * 0.5);
                    let (lx, ly) = (lens[0] + lens[2] * 0.5, lens[1] + lens[3] * 0.5);
                    assert!(
                        (sx - lx).abs() < 1.0 && (sy - ly).abs() < 1.0,
                        "{scene}: lens centred"
                    );
                }
                "viewer-video" | "viewer-video-portrait" => {
                    assert!(rt.presented("viewer").is_some());
                }
                // The player extras live in thread-local state that every scene setup rewrites, so
                // their own panels are checked by the viewer's tests; here the viewer must render.
                "viewer-video-help"
                | "viewer-video-stats"
                | "viewer-video-speed"
                | "viewer-video-more"
                | "viewer-video-captions"
                | "viewer-video-subtitles"
                | "viewer-video-funscript"
                | "viewer-video-funscript-light" => {
                    assert!(rt.presented("viewer").is_some(), "{scene}: viewer");
                }
                "viewer-pane" | "viewer-pane-video" => {
                    assert!(rt.presented("phoenix-shell").is_some());
                    assert!(rt.presented("viewer-pane").is_some());
                }
                "set-oled" => {
                    assert!(rt.presented("phoenix-shell").is_some());
                    assert!(rt.presented("grid-canvas").is_some());
                }
                "list" => {
                    assert!(rt.presented("phoenix-shell").is_some());
                    assert!(rt.presented("list-header-row").is_some());
                }
                "prefs-ai-models"
                | "prefs-ai-tasks"
                | "prefs-ai-local"
                | "prefs-ai-files"
                | "prefs-password-oled"
                | "prefs-sidebar-light"
                | "prefs-controls"
                | "prefs-auto-import" => {
                    assert!(rt.presented("settings-modal").is_some(), "{scene}: modal");
                    assert!(rt.presented("settings-nav").is_some(), "{scene}: nav");
                }
                "app-menu" | "app-menu-light" | "app-menu-collapsed" | "app-menu-edit"
                | "app-menu-find" => {
                    assert!(rt.presented("app-menu").is_some(), "{scene}: menu");
                    assert!(rt.presented("app-menu-button").is_some(), "{scene}: button");
                }
                "locked" => {
                    assert!(rt.presented("lock-card").is_some(), "{scene}: lock card");
                    assert!(!live(&rt, "phoenix-shell"), "{scene}: library hidden");
                }
                "library-preparing" => {
                    assert!(
                        rt.presented("library-preparing-card").is_some(),
                        "{scene}: card"
                    );
                    assert!(
                        rt.presented("library-preparing-retry").is_none(),
                        "{scene}: no retry"
                    );
                    assert!(!live(&rt, "phoenix-shell"), "{scene}: library hidden");
                }
                "library-switching" => {
                    assert!(
                        rt.presented("library-preparing-card").is_some(),
                        "{scene}: card"
                    );
                    assert!(
                        rt.presented("library-preparing-next").is_some(),
                        "{scene}: next"
                    );
                    assert!(
                        rt.presented("library-preparing-retry").is_none(),
                        "{scene}: no retry"
                    );
                    assert!(!live(&rt, "phoenix-shell"), "{scene}: library hidden");
                }
                "library-open-failed" => {
                    assert!(
                        rt.presented("library-preparing-retry").is_some(),
                        "{scene}: retry"
                    );
                    assert!(!live(&rt, "phoenix-shell"), "{scene}: library hidden");
                }
                "about" => {
                    assert!(rt.presented("about-card").is_some(), "{scene}: about");
                }
                "quick-switcher"
                | "quick-switcher-filter"
                | "quick-switcher-tags"
                | "quick-switcher-tags-light"
                | "quick-switcher-smart" => {
                    assert!(
                        rt.presented("quick-switcher-panel").is_some(),
                        "{scene}: panel"
                    );
                    assert!(
                        rt.presented("quick-switcher-footer").is_some(),
                        "{scene}: footer"
                    );
                }
                "actions" | "actions-empty" | "actions-editor" => {
                    assert!(rt.presented("phoenix-shell").is_some());
                    assert!(rt.presented("actions-panel").is_some(), "{scene}: panel");
                    assert!(live(&rt, "actions-header"), "{scene}: header");
                }
                "filter-tags" | "filter-color" | "filter-add" | "filter-shape" => {
                    assert!(rt.presented("phoenix-shell").is_some());
                    assert!(rt.presented("filter-popover").is_some(), "{scene}: popover");
                    assert!(rt.presented("header-filter-bar").is_some());
                }
                "view-menu" | "view-menu-light" => {
                    assert!(rt.presented("view-menu").is_some(), "{scene}: view popover");
                    assert!(rt.presented("layout-grid").is_some());
                }
                "search-scope" => assert!(rt.presented("search-scope-menu").is_some()),
                "image-search" => {
                    assert!(rt.presented("image-search-menu").is_some());
                    assert!(rt.presented("image-search-selected").is_some());
                }
                docked if docked.starts_with("subfolders-") => {
                    assert!(rt.presented("subfolder-strip").is_some(), "{docked}: panel");
                    assert!(
                        rt.presented("subfolder-divider").is_some(),
                        "{docked}: divider"
                    );
                    assert!(rt.presented("folder-items").is_some(), "{docked}: items");
                }
                "runner-popover" | "runner-popover-light" => {
                    assert!(rt.presented("runner-popover").is_some(), "{scene}: popover");
                    assert!(
                        rt.presented("runner-manage").is_some(),
                        "{scene}: manage link"
                    );
                }
                "funscript-devices" => {
                    assert!(rt.presented("runner-panel").is_some(), "{scene}: panel");
                    assert!(rt.presented("set-funscript-key").is_some(), "{scene}: key");
                    assert!(
                        rt.presented("set-funscript-url").is_some(),
                        "{scene}: address"
                    );
                }
                "tagger-selection" | "tagger-selection-light" => {
                    for key in [
                        "tagger-scope-Selection",
                        "tagger-start-images",
                        "tagger-start-videos",
                        "tagger-limit-input",
                    ] {
                        assert!(rt.presented(key).is_some(), "{scene}: {key}");
                    }
                }
                "tagger-run"
                | "tagger-run-light"
                | "tagger-thresholds"
                | "tagger-thresholds-light"
                | "tagger-labels"
                | "tagger-folders"
                | "tagger-models"
                | "tagger-models-light" => {
                    assert!(rt.presented("runner-panel").is_some(), "{scene}: panel");
                    assert!(rt.presented("tagger-tabs").is_some(), "{scene}: tabs");
                }
                "sync-to-eagle" => {
                    assert!(rt.presented("dialog-panel").is_some(), "{scene}: dialog");
                    assert!(
                        rt.presented("sync-eagle-summary").is_some(),
                        "{scene}: counts"
                    );
                    assert!(
                        rt.presented("dialog-primary").is_some(),
                        "{scene}: primary button"
                    );
                }
                other => panic!("unexpected scene {other}"),
            }
        });
    }

    #[test]
    fn tagger_scope_changes_keep_one_copy_of_each_control_on_screen() {
        let mut state = runner_ui::scene_selection(true);
        let _guard =
            plugins::TestPluginsGuard::install_and_enable(&mut state, &[autotagger::PLUGIN_ID]);
        state.tagger_panel.scope = autotagger::ScopeKind::New;
        state.tagger_panel.notice = Some((false, "Previous error".into()));
        let mut rt = design_frame(state, WINDOW);
        let controls = ["tagger-limit-input", "tagger-start-images", "tagger-dry"];
        let paths = controls.map(|key| {
            rt.elements()
                .into_iter()
                .find(|el| el.key.as_deref() == Some(key))
                .unwrap()
                .path
        });
        for (scope, expected) in [
            ("Selection", autotagger::ScopeKind::Selection),
            ("Folder", autotagger::ScopeKind::Folder),
            ("Search", autotagger::ScopeKind::Search),
            ("New items", autotagger::ScopeKind::New),
        ] {
            click(&mut rt, &format!("tagger-scope-{scope}"));
            assert_eq!(rt.state.tagger_panel.scope, expected);
            assert!(rt.state.tagger_panel.notice.is_none());
            for _ in 0..3 {
                let elements = rt.elements();
                for (key, path) in controls.iter().zip(&paths) {
                    let mut matches = elements.iter().filter(|el| el.key.as_deref() == Some(key));
                    let control = matches.next().unwrap();
                    assert!(
                        !control.exiting && matches.next().is_none(),
                        "{scope}: duplicate {key}"
                    );
                    assert_eq!(&control.path, path, "{scope}: {key} changed identity");
                }
                if expected == autotagger::ScopeKind::Selection {
                    let tip = rect(&rt, "tagger-selection-hint");
                    let sample = rect(&rt, "tagger-sample");
                    assert!(
                        tip[1] + tip[3] <= sample[1],
                        "selection hint overlaps sample"
                    );
                }
                rt.frame(1.0 / 60.0);
            }
        }
    }

    #[test]
    fn invalid_limit_disables_passes_without_running_their_handlers() {
        let mut state = runner_ui::scene_selection(true);
        let _guard =
            plugins::TestPluginsGuard::install_and_enable(&mut state, &[autotagger::PLUGIN_ID]);
        state.tagger_panel.limit_edit = rune::TextEdit::new("0");
        let mut rt = design_frame(state, WINDOW);
        assert!(live(&rt, "tagger-limit-error"));
        for key in ["tagger-start-images", "tagger-start-videos"] {
            let [x, y, w, h] = rect(&rt, key);
            rt.pointer_down(x + w / 2.0, y + h / 2.0);
            rt.pointer_up(x + w / 2.0, y + h / 2.0);
            rt.frame(1.0 / 60.0);
            assert!(
                rt.state.tagger_panel.notice.is_none(),
                "{key} handled a disabled press"
            );
            assert!(!rt.state.tagger_panel.starting());
        }
    }

    /// `--snap` draws one frame, so the first frame's layout must already be the settled one:
    /// the guess used before the folder view is measured has to match the real chrome.
    #[test]
    fn subfolder_panel_first_frame_matches_the_settled_layout() {
        for size in [(1440.0, 900.0), (1280.0, 720.0)] {
            for dock in [SubfolderDock::Top, SubfolderDock::Bottom] {
                let mut state = DesktopState::default();
                scene_subfolder_dock(&mut state, true, dock);
                let mut rt = Runtime::new(state, view, size, Env::new(true, 1.0));
                rt.frame(0.0);
                let first = rect(&rt, "subfolder-strip");
                for _ in 0..8 {
                    rt.frame(1.0 / 60.0);
                }
                let settled = rect(&rt, "subfolder-strip");
                assert!(
                    (first[3] - settled[3]).abs() < 1.0,
                    "{dock:?} {size:?}: first {first:?} vs settled {settled:?}"
                );
            }
        }
    }

    #[test]
    fn settings_tabs_stay_strictly_inside_modal_bounds_at_1440_and_1280() {
        use crate::state::SettingsTab;
        use rayon::prelude::*;
        let tabs = [
            SettingsTab::General,
            SettingsTab::Appearance,
            SettingsTab::Viewer,
            SettingsTab::AutoTagging,
            SettingsTab::Plugins,
            SettingsTab::McpAndSync,
            SettingsTab::Shortcuts,
            SettingsTab::Sidebar,
            SettingsTab::Controls,
            SettingsTab::Notifications,
            SettingsTab::Password,
            SettingsTab::AutoImport,
            SettingsTab::AutoFiling,
            SettingsTab::Backup,
            SettingsTab::AiModels,
            SettingsTab::Developer,
        ];
        let cases: Vec<((f32, f32), SettingsTab, bool)> = [(1440.0, 900.0), (1280.0, 720.0)]
            .into_iter()
            .flat_map(|size| {
                tabs.into_iter().flat_map(move |tab| {
                    [true, false].into_iter().map(move |dark| (size, tab, dark))
                })
            })
            .collect();
        cases.into_par_iter().for_each(|((win_w, win_h), tab, dark)| {
            let state = scene_settings_tab(dark, tab);
            let mut rt = Runtime::new(state, view, (win_w, win_h), Env::new(dark, 2.0));
            rt.frame(0.0);
            rt.frame(0.0);
            let modal = rect(&rt, "settings-modal");
            let right_edge = modal[0] + modal[2];
            for el in rt.elements() {
                if !el.path.contains("settings-modal/") || el.exiting {
                    continue;
                }
                let [x, _y, w, _h] = el.rect;
                assert!(
                    x >= modal[0] - 1.5 && x + w <= right_edge + 1.5,
                    "settings overflow at {win_w}x{win_h} dark={dark} tab={tab:?}: {} rect={:?} outside modal={:?}",
                    el.path,
                    el.rect,
                    modal
                );
            }
            if tab == SettingsTab::McpAndSync {
                let sw = rect(&rt, "set-mcp-enabled");
                assert!(
                    sw[0] + sw[2] <= right_edge - 8.0,
                    "set-mcp-enabled toggle must remain visible inside modal: sw={sw:?} modal={modal:?}"
                );
            }
        });
    }

    #[test]
    fn populated_auto_filing_tab_stays_inside_modal_bounds_at_1440_and_1280() {
        use crate::auto_filing_ui::{
            ActionKind, ConditionKind, DesktopApplyState, DesktopPreviewState, RuleEditorDraft,
        };
        use crate::library::AutoFilingPreviewItem;
        use crate::library::AutoFilingPreviewReport;
        use crate::state::SettingsTab;
        use phoenix_core::auto_filing::{
            AUTO_FILING_ACTOR, AutoFilingRule, MatchMode, Orientation, RuleAction, RuleCondition,
        };
        use phoenix_core::{ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId};

        for (win_w, win_h) in [(1440.0, 900.0), (1280.0, 720.0)] {
            for dark in [true, false] {
                for action_kind in [
                    ActionKind::AddTags,
                    ActionKind::AddToFolder,
                    ActionKind::SetStar,
                    ActionKind::SetFavourite,
                ] {
                    let mut state = scene_settings_tab(dark, SettingsTab::AutoFiling);
                    // Add a very long unlocked folder name to stress AddToFolder truncation.
                    if let Some(first) = state.folders.first_mut() {
                        first.name =
                            "Very Long Reference Folder Name That Must Truncate Cleanly Inside Preferences Modal"
                                .to_string();
                    }
                    let first_folder_key = state
                        .folders
                        .first()
                        .map(|f| {
                            f.eagle_id
                                .as_ref()
                                .map(|e| e.0.clone())
                                .unwrap_or_else(|| f.id.0.to_string())
                        })
                        .unwrap_or_else(|| "1".into());
                    state.auto_filing.rules = vec![AutoFilingRule {
                        id: "r-pop-1".into(),
                        name: "Pixiv High-Resolution Character Illustrations & Concept Sheets"
                            .into(),
                        enabled: true,
                        priority: 1,
                        match_mode: MatchMode::All,
                        conditions: vec![
                            RuleCondition::DomainContains("pixiv.net".into()),
                            RuleCondition::ExtensionIn(vec!["png".into(), "webp".into()]),
                            RuleCondition::Orientation(Orientation::Landscape),
                        ],
                        actions: vec![
                            RuleAction::AddTags {
                                tags: vec!["pixiv".into(), "illustration".into(), "hd".into()],
                            },
                            RuleAction::AddToFolder {
                                folder_id: first_folder_key.clone(),
                            },
                            RuleAction::SetStar {
                                star: 5,
                                only_if_unrated: true,
                            },
                        ],
                        stop_on_match: true,
                    }];
                    let mut editor = RuleEditorDraft::from_rule(&state.auto_filing.rules[0]);
                    editor.cond_kind = ConditionKind::NameMatchesGlob;
                    editor.action_kind = action_kind;
                    editor.action_folder_key = Some(first_folder_key);
                    state.auto_filing.editor = editor;
                    state.auto_filing.editor_open = true;
                    state.auto_filing.preview = Some(DesktopPreviewState {
                        title: "Preview: All Enabled Rules".into(),
                        report: AutoFilingPreviewReport {
                            scanned_count: 142,
                            skipped_locked_folders: 2,
                            matches: vec![AutoFilingPreviewItem {
                                item_id: ItemId(1),
                                name: "extremely_long_character_concept_art_illustration_final_v23_revised_4k"
                                    .into(),
                                matched_rule_ids: vec!["r-pop-1".into()],
                                add_tags: vec!["pixiv".into(), "illustration".into(), "hd".into()],
                                add_folders: vec![(
                                    FolderId(1),
                                    "Very Long Reference Folder Name".into(),
                                )],
                                set_star: Some(5),
                                set_favourite: Some(true),
                            }],
                        },
                    });
                    state.auto_filing.last_apply = Some(DesktopApplyState {
                        matched_items: 42,
                        applied_ops: 126,
                        skipped_locked_folders: 3,
                        change_set: Some(ChangeSet {
                            id: ChangeSetId(99),
                            summary: "Auto-filing rules (42 items)".into(),
                            actor: AUTO_FILING_ACTOR.into(),
                            created_at_ms: 1000,
                            state: ChangeSetState::Applied,
                            ops: Vec::new(),
                        }),
                    });

                    let mut rt = Runtime::new(state, view, (win_w, win_h), Env::new(dark, 2.0));
                    rt.frame(0.0);
                    rt.frame(0.0);
                    let modal = rect(&rt, "settings-modal");
                    let right_edge = modal[0] + modal[2];
                    for el in rt.elements() {
                        if !el.path.contains("settings-modal/") || el.exiting {
                            continue;
                        }
                        let [x, _y, w, _h] = el.rect;
                        assert!(
                            x >= modal[0] - 1.5 && x + w <= right_edge + 1.5,
                            "populated AutoFiling overflow at {win_w}x{win_h} dark={dark} action={action_kind:?}: {} rect={:?} outside modal={:?}",
                            el.path,
                            el.rect,
                            modal
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn demo_fixture_is_generic_and_ships_no_media() {
        for view in [
            ActiveView::SetsGrid,
            ActiveView::SetDetail,
            ActiveView::AllItems,
        ] {
            let state = demo_state(true, view);
            assert!(state.item_media_paths.is_empty(), "no demo media files");
            assert!(
                state.folder_meta.values().all(|m| m.cover_path.is_none()),
                "no demo cover images"
            );
            assert_eq!(state.layout_mode, LayoutMode::Justified);
            assert_eq!(state.library_name, APP_NAME);
            let names: Vec<&str> = state.folders.iter().map(|f| f.name.as_str()).collect();
            for expected in ["Photography", "Architecture", "Motion", "UI Design"] {
                assert!(names.contains(&expected), "{expected} folder");
            }
        }

        let set = demo_state(true, ActiveView::SetDetail);
        assert_eq!(set.active_folder, Some(DEMO_SET));
        assert_eq!(set.store.len(), DEMO_SET_ITEMS as usize);
        assert_eq!(set.selected_item, Some(ItemId(DEMO_SELECTED_ITEM)));
        let kinds = |kind: MediaKind| set.store.resident().filter(|i| i.kind == kind).count();
        assert!(kinds(MediaKind::Video) >= 4);
        assert!(kinds(MediaKind::AnimatedImage) >= 2);
        let portrait = set.store.resident().filter(|i| i.height > i.width).count();
        let landscape = set.store.resident().filter(|i| i.width > i.height).count();
        let square = set.store.resident().filter(|i| i.width == i.height).count();
        assert!(portrait > 0 && landscape > 0 && square > 0);
        // Folders nest three deep: Photography › Travel › Kyoto 2025.
        let parent = |id: FolderId| {
            set.folders
                .iter()
                .find(|f| f.id == id)
                .and_then(|f| f.parent_id)
        };
        assert_eq!(parent(DEMO_SET), Some(FolderId(10)));
        assert_eq!(parent(FolderId(10)), Some(FolderId(1)));
        let detail = set.selected_item_detail.as_ref().expect("inspector detail");
        assert_eq!(detail.tags.iter().filter(|t| t.suggested).count(), 2);

        let sets = demo_state(true, ActiveView::SetsGrid);
        assert_eq!(sets.active_folder, Some(DEMO_PARENT_FOLDER));
        assert!(!sets.inspector_open);
        assert!(!demo_state(false, ActiveView::SetsGrid).dark);
    }

    #[test]
    fn inspector_and_assistant_docks_toggle_from_the_header() {
        let mut rt = runtime(demo_state(true, ActiveView::SetDetail));
        rt.frame(0.0);
        assert!(rt.presented("inspector").is_some());
        assert!(!live(&rt, "assistant"));

        click(&mut rt, "header-inspector");
        assert!(!rt.state.inspector_open);
        assert!(!live(&rt, "inspector"));
        click(&mut rt, "header-inspector");
        assert!(rt.state.inspector_open);
        assert!(rt.presented("inspector").is_some());

        click(&mut rt, "header-assistant");
        assert!(rt.state.assistant_open);
        assert!(rt.presented("assistant").is_some());
        click(&mut rt, "header-assistant");
        assert!(!rt.state.assistant_open);
        assert!(!live(&rt, "assistant"));
    }

    #[test]
    fn pane_toggles_stay_inside_the_main_panel() {
        for (width, inspector, assistant) in [
            (1024.0, true, false),
            (1024.0, false, false),
            (1440.0, true, false),
            (1440.0, true, true),
            (1920.0, false, false),
        ] {
            let state = DesktopState {
                inspector_open: inspector,
                assistant_open: assistant,
                ..demo_state(true, ActiveView::SetDetail)
            };
            let mut rt = Runtime::new(state, view, (width, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            let panel = rect(&rt, "main-panel");
            let panel_right = panel[0] + panel[2];
            if width >= 1440.0 && !assistant {
                // The default window (inspector docked) keeps the zoom slider and view controls.
                for key in ["header-zoom", "header-theme", "header-view"] {
                    assert!(live(&rt, key), "{key} at {width} (inspector {inspector})");
                }
            }
            for key in ["header-inspector", "header-assistant", "header-filters"] {
                // The smallest toolbar leaves the Assistant to the menu and the palette.
                if !live(&rt, key) {
                    assert_eq!(key, "header-assistant", "{key} must stay at {width}");
                    assert!(
                        width <= 1024.0 && inspector,
                        "the Assistant toggle is only dropped in the Micro toolbar"
                    );
                    continue;
                }
                let control = rect(&rt, key);
                assert!(
                    control[0] + control[2] <= panel_right + 0.5,
                    "{key} ends at {} past the panel edge {panel_right} at {width} \
                     (inspector {inspector}, assistant {assistant})",
                    control[0] + control[2]
                );
            }
        }
    }

    #[test]
    fn double_click_opens_the_viewer_and_close_returns_to_the_shell() {
        let mut rt = runtime(demo_state(true, ActiveView::SetDetail));
        rt.frame(0.0);
        assert!(rt.presented("phoenix-shell").is_some());

        double_click(&mut rt, "item-card-0");
        assert_eq!(rt.state.selected_item, Some(ItemId(1)));
        assert!(rt.state.viewer_open);
        assert!(rt.presented("viewer").is_some());
        assert!(!live(&rt, "phoenix-shell"));

        click(&mut rt, "viewer-close");
        assert!(!rt.state.viewer_open);
        assert!(rt.presented("phoenix-shell").is_some());
        assert_eq!(rt.state.selected_item, Some(ItemId(1)));
    }

    #[test]
    fn filter_popover_opens_from_the_filter_strip_and_closes() {
        let mut rt = runtime(demo_state(true, ActiveView::AllItems));
        rt.frame(0.0);
        click(&mut rt, "filter-chip-add");
        assert!(rt.state.filter_popover_open);
        assert!(rt.presented("filter-popover").is_some());
        assert!(global_shortcut(
            &mut rt.state,
            &key_event(Key::Escape, Mods::default())
        ));
        assert!(!rt.state.filter_popover_open);
    }

    #[test]
    fn escape_exits_color_filter_picker_even_with_hex_focused_and_keeps_selection() {
        let mut state = demo_state(true, ActiveView::AllItems);
        state.select_single(ItemId(1));
        let mut rt = runtime(state);
        rt.on_key = Some(on_key);
        rt.frame(0.0);

        click(&mut rt, "filter-chip-color");
        assert!(rt.state.filter_popover_open);
        assert_eq!(rt.state.filter_ui.kind, filter_ui::FilterKind::Color);
        assert!(rt.presented("filter-hex").is_some());

        // Focus the custom color hex field inside the Color picker popover, then press Escape.
        click(&mut rt, "filter-hex");
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(
            !rt.state.filter_popover_open,
            "Escape closes the color filter picker popover even when its hex input has focus"
        );
        assert_eq!(
            rt.state.selected_item,
            Some(ItemId(1)),
            "closing the color picker must not clear the grid selection"
        );

        // A second Escape now clears the grid selection as expected.
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item, None);
    }

    #[test]
    fn escape_exits_viewer_colour_picker_before_closing_viewer_or_fullscreen() {
        let mut state = demo_state(true, ActiveView::AllItems);
        state.select_single(ItemId(1));
        state.viewer_open = true;
        state.viewer_fullscreen = true;
        state.viewer_inspector_open = true;
        let mut rt = runtime(state);
        rt.on_key = Some(on_key);
        rt.frame(0.0);

        // Arm the colour picker from the viewer tools menu, then focus an inspector text field:
        // Escape still exits ONLY the colour picker first and keeps fullscreen + viewer open.
        click(&mut rt, "viewer-edit-menu");
        click(&mut rt, "edit-menu-pick-color");
        assert!(rt.state.viewer_edit.eyedropper);
        assert!(live(&rt, "picker-chip"));

        click(&mut rt, "inspector-note-input");
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(
            !rt.state.viewer_edit.eyedropper,
            "Escape exits the viewer colour picker even when an inspector text field is focused"
        );
        assert!(!live(&rt, "picker-chip"));
        assert!(
            rt.state.viewer_open && rt.state.viewer_fullscreen,
            "Escape exiting the colour picker must keep fullscreen and the viewer open"
        );

        // In the normal (unfocused) flow: arm colour picker -> 1st Esc exits picker, 2nd exits
        // fullscreen, 3rd closes the viewer.
        click(&mut rt, "viewer-edit-menu");
        click(&mut rt, "edit-menu-pick-color");
        assert!(rt.state.viewer_edit.eyedropper);
        assert!(live(&rt, "picker-chip"));

        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(!rt.state.viewer_edit.eyedropper);
        assert!(!live(&rt, "picker-chip"));
        assert!(rt.state.viewer_open && rt.state.viewer_fullscreen);

        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(rt.state.viewer_open && !rt.state.viewer_fullscreen);

        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(!rt.state.viewer_open);
    }

    #[test]
    fn main_window_escape_closes_popover_not_detached_eyedropper() {
        let mut state = demo_state(true, ActiveView::AllItems);
        state.select_single(ItemId(1));
        state.viewer_open = false;
        state.viewer_detached = true;
        state.viewer_edit.eyedropper = true;
        state.filter_popover_open = true;
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Escape, Mods::default())
        ));
        assert!(
            !state.filter_popover_open,
            "main-window Escape must close the main window's active popover"
        );
        assert!(
            state.viewer_edit.eyedropper,
            "main-window Escape must not hijack the detached viewer's eyedropper"
        );
    }

    /// The demo has no library, so no op log: Apply says so and the proposal stays Proposed
    /// instead of claiming ops that never ran.
    #[test]
    fn applying_the_demo_proposal_without_a_library_is_refused() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.assistant_open = true;
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-7-apply");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Open a library to apply assistant changes")
        );
        assert!(rt.presented("status-toast").is_some());
        assert!(rt.state.applied_history.is_empty());
        assert!(rt.presented("assistant-undo").is_none());
        assert!(rt.presented("changeset-7-apply").is_some());
        assert_eq!(
            rt.state.assistant_messages[1]
                .proposal
                .as_ref()
                .map(|p| p.state),
            Some(ChangeSetState::Proposed)
        );
    }

    /// On a live library the toast's Undo pill undoes the applied change set.
    #[test]
    fn applying_a_proposal_on_a_library_shows_a_toast_whose_undo_reverts_it() {
        let (lib, dir) = crate::library::tests::seeded_library("main-assistant-apply");
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.live_library = Some(Arc::new(lib));
        state.assistant_open = true;
        state.assistant_messages[1].proposal = Some(ChangeSet {
            ops: vec![ChangeOp::SetSeen {
                item_id: ItemId(4),
                seen: true,
            }],
            ..demo_change_set()
        });
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-7-apply");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some(format!("Applied: {}", demo_change_set().summary).as_str())
        );
        assert!(rt.presented("status-toast").is_some());
        click(&mut rt, "status-toast-undo");
        assert!(rt.state.applied_history.is_empty());
        assert_eq!(
            rt.state.assistant_messages[1]
                .proposal
                .as_ref()
                .map(|p| p.state),
            Some(ChangeSetState::Undone)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn z_toggles_the_loupe_in_every_open_viewer_and_respects_text_focus() {
        let z = text_key("z");
        // Lightbox.
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_open = true;
        assert!(global_shortcut(&mut state, &z));
        assert!(state.viewer_loupe_active, "lightbox Z turns the loupe on");
        assert!(global_shortcut(&mut state, &z));
        assert!(!state.viewer_loupe_active, "and off");
        // Caps Lock reports an upper-case Z with no Shift held: still the loupe.
        assert!(global_shortcut(&mut state, &text_key("Z")));
        assert!(state.viewer_loupe_active, "Caps Lock Z toggles too");

        // Docked viewer pane only.
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_open = false;
        state.viewer_pane_open = true;
        assert!(global_shortcut(&mut state, &z));
        assert!(state.viewer_loupe_active, "pane Z turns the loupe on");

        // Detached viewer window open, main window focused.
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_open = false;
        state.viewer_detached = true;
        assert!(global_shortcut(&mut state, &z));
        assert!(state.viewer_loupe_active, "detached Z turns the loupe on");

        // No viewer at all: Z is not the loupe.
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_open = false;
        state.viewer_pane_open = false;
        global_shortcut(&mut state, &z);
        assert!(!state.viewer_loupe_active);

        // Typing in a text field: Z is text, never the loupe.
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_pane_open = true;
        global_shortcut_with_focus(&mut state, &z, true);
        assert!(!state.viewer_loupe_active);
    }

    #[test]
    fn global_shortcuts_cover_palette_escape_and_selection() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.clear_selection();
        assert!(!state.command_palette_open);

        let ctrl_k = key_event(
            Key::Command('k'),
            Mods {
                cmd: true,
                ..Mods::default()
            },
        );
        assert!(global_shortcut(&mut state, &ctrl_k));
        assert!(state.command_palette_open);

        let escape = key_event(Key::Escape, Mods::default());
        assert!(global_shortcut(&mut state, &escape));
        assert!(!state.command_palette_open);

        state.pairing_modal_open = true;
        assert!(global_shortcut(&mut state, &escape));
        assert!(!state.pairing_modal_open);
        state.smart_folder_editor_open = true;
        assert!(global_shortcut(&mut state, &escape));
        assert!(!state.smart_folder_editor_open);

        state.viewer_open = true;
        assert!(global_shortcut(&mut state, &escape));
        assert!(!state.viewer_open);

        let text = |s: &str| key_event(Key::Text(s.to_string()), Mods::default());
        state.select_single(ItemId(1));
        assert!(global_shortcut(&mut state, &text("j")));
        assert_eq!(state.selected_item, Some(ItemId(2)));
        assert!(global_shortcut(&mut state, &text("k")));
        assert_eq!(state.selected_item, Some(ItemId(1)));

        assert!(global_shortcut(&mut state, &escape));
        assert_eq!(state.selected_item, None);
        assert!(!global_shortcut(&mut state, &escape));
    }

    #[test]
    fn board_delete_never_trashes_hidden_grid_item_and_escape_respects_popovers() {
        let mut state = demo_state(true, ActiveView::AllItems);
        let grid_item = state.selected_item.expect("grid item selected");
        let _board_id = state
            .create_board(Some("Ref".into()), &[grid_item])
            .expect("board created");
        assert_eq!(state.active_view, ActiveView::Board);
        assert!(!state.board.has_selection());
        assert_eq!(state.selected_item, Some(grid_item));

        // Delete on Board with no board item selected MUST be consumed and must NOT trash
        // the hidden Grid selection.
        let delete = key_event(Key::Delete, Mods::default());
        assert!(global_shortcut(&mut state, &delete));
        assert!(
            state.store.get_by_id(grid_item).is_some(),
            "hidden grid item must not be trashed by Delete on Board"
        );
        assert_eq!(state.active_board().unwrap().items.len(), 1);

        // Same for Backspace when Read-Only Mode is on and a board item IS selected.
        let bi_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(bi_id.clone());
        state.prefs.read_only_mode = true;
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Backspace, Mods::default())
        ));
        assert!(state.store.get_by_id(grid_item).is_some());
        assert_eq!(state.active_board().unwrap().items.len(), 1);
        state.prefs.read_only_mode = false;

        // Escape dismisses open popovers/command palette BEFORE deselecting the board item,
        // and never clears the hidden Grid selection.
        let escape = key_event(Key::Escape, Mods::default());
        state.command_palette_open = true;
        assert!(global_shortcut(&mut state, &escape));
        assert!(!state.command_palette_open);
        assert!(state.board.is_selected(&bi_id));

        assert!(global_shortcut(&mut state, &escape));
        assert!(!state.board.has_selection());
        assert_eq!(
            state.selected_item,
            Some(grid_item),
            "Escape on Board must not clear hidden Grid selection"
        );
    }

    #[test]
    fn board_ctrl_a_selects_visible_board_cards_without_modifying_grid_selection() {
        let mut state = demo_state(true, ActiveView::AllItems);
        let first_grid = state.selected_item.expect("grid item selected");
        let all_ids: Vec<ItemId> = (0..state.store.len().min(3))
            .filter_map(|i| state.store.id_at(i))
            .collect();
        assert!(all_ids.len() >= 2);
        let _board_id = state
            .create_board(Some("Refs".into()), &all_ids)
            .expect("board created");
        assert_eq!(state.active_view, ActiveView::Board);
        assert_eq!(state.selected_item, Some(first_grid));
        assert!(state.multi_selection.len() <= 1);
        let grid_sel_before = state.multi_selection.clone();

        // Ctrl+A selects all visible board cards and leaves hidden library grid selection alone.
        let ctrl_a = key_event(
            Key::Command('a'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        assert!(global_shortcut(&mut state, &ctrl_a));
        assert_eq!(state.board.selected_count(), all_ids.len());
        assert_eq!(state.selected_item, Some(first_grid));
        assert_eq!(state.multi_selection, grid_sel_before);

        // Cmd+A also works identically without touching the library grid selection.
        state.board.clear_selection();
        let cmd_a = key_event(
            Key::Command('a'),
            Mods {
                cmd: true,
                ..Mods::default()
            },
        );
        assert!(global_shortcut(&mut state, &cmd_a));
        assert_eq!(state.board.selected_count(), all_ids.len());
        assert_eq!(state.multi_selection, grid_sel_before);

        // Press G to toggle grayscale on all selected board cards, then Ctrl+Z to undo in one step.
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Text("g".into()), Mods::default())
        ));
        assert!(
            state
                .active_board()
                .unwrap()
                .items
                .iter()
                .all(|it| it.grayscale)
        );
        let ctrl_z = key_event(
            Key::Command('z'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        assert!(global_shortcut(&mut state, &ctrl_z));
        assert!(
            state
                .active_board()
                .unwrap()
                .items
                .iter()
                .all(|it| !it.grayscale)
        );

        // Escape cancels an active board crop session BEFORE clearing board selection, and Enter
        // commits the crop session instead of opening the hidden grid item in the viewer.
        let first_card_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(first_card_id.clone());
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Text("c".into()), Mods::default())
        ));
        assert!(state.board.has_crop_session());
        state.board.crop_session.as_mut().unwrap().working_crop = phoenix_core::CropRect {
            x: 0,
            y: 0,
            w: phoenix_core::CROP_UNIT / 2,
            h: phoenix_core::CROP_UNIT / 2,
        };
        // First Escape cancels crop without clearing selection or mutating the card.
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Escape, Mods::default())
        ));
        assert!(!state.board.has_crop_session());
        assert!(state.board.is_selected(&first_card_id));
        assert_eq!(state.active_board().unwrap().items[0].crop, None);
        // Second Escape clears board selection.
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Escape, Mods::default())
        ));
        assert!(!state.board.has_selection());

        // Enter commits active crop session without opening the hidden grid viewer.
        state.board.select_single(first_card_id);
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Text("c".into()), Mods::default())
        ));
        let half = phoenix_core::CropRect {
            x: 0,
            y: 0,
            w: phoenix_core::CROP_UNIT / 2,
            h: phoenix_core::CROP_UNIT,
        };
        state.board.crop_session.as_mut().unwrap().working_crop = half;
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Enter, Mods::default())
        ));
        assert!(!state.board.has_crop_session());
        assert!(!state.viewer_open);
        assert_eq!(state.active_board().unwrap().items[0].crop, Some(half));
    }

    #[test]
    fn captions_history_and_duplicates_shortcuts() {
        let mut state = demo_state(true, ActiveView::AllItems);
        let text = |s: &str| key_event(Key::Text(s.to_string()), Mods::default());
        assert!(state.show_captions);
        assert!(global_shortcut(&mut state, &text("c")));
        assert!(!state.show_captions);
        assert!(global_shortcut(&mut state, &text("C")));
        assert!(state.show_captions);

        let alt = Mods {
            alt: true,
            ..Mods::default()
        };
        state.open_folder_generic(FolderId(10));
        state.open_folder_generic(DEMO_SET);
        assert!(global_shortcut(&mut state, &key_event(Key::Left, alt)));
        assert_eq!(state.active_folder, Some(FolderId(10)));
        assert!(global_shortcut(&mut state, &key_event(Key::Left, alt)));
        assert_eq!(state.active_view, ActiveView::AllItems);
        assert!(global_shortcut(&mut state, &key_event(Key::Right, alt)));
        assert_eq!(state.active_folder, Some(FolderId(10)));

        let ctrl_shift = Mods {
            ctrl: true,
            shift: true,
            ..Mods::default()
        };
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Command('d'), ctrl_shift)
        ));
        assert_eq!(state.active_view, ActiveView::Duplicates);
        assert!(global_shortcut(&mut state, &key_event(Key::Left, alt)));
        assert_eq!(state.active_folder, Some(FolderId(10)));
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Text("D".to_string()), ctrl_shift)
        ));
        assert_eq!(state.active_view, ActiveView::Duplicates);
    }

    #[test]
    fn home_end_and_page_keys_scroll_the_grid_and_leave_the_viewer_alone() {
        let mut rt = runtime(demo_state(true, ActiveView::AllItems));
        rt.state.total_items = 500_000;
        rt.state
            .set_window_items((1..=2_000).map(demo_summary).collect());
        rt.frame(0.0);
        rt.frame(0.0);
        let none = Mods::default();
        assert!(global_shortcut(&mut rt.state, &key_event(Key::End, none)));
        assert!(rt.state.scroll_px() > 0.0, "End scrolls to the bottom");
        let at_end = rt.state.scroll_px();
        assert!(global_shortcut(
            &mut rt.state,
            &key_event(Key::PageUp, none)
        ));
        assert!(rt.state.scroll_px() < at_end, "PageUp scrolls back");
        assert!(global_shortcut(&mut rt.state, &key_event(Key::Home, none)));
        assert_eq!(rt.state.scroll_px(), 0.0);
        assert!(global_shortcut(
            &mut rt.state,
            &key_event(Key::PageDown, none)
        ));
        assert!(rt.state.scroll_px() > 0.0);

        rt.state.viewer_open = true;
        let held = rt.state.scroll_px();
        assert!(!global_shortcut(&mut rt.state, &key_event(Key::End, none)));
        assert_eq!(
            rt.state.scroll_px(),
            held,
            "the viewer owns the keys while it is open"
        );
    }

    #[test]
    fn brackets_always_route_through_open_folder_generic() {
        let mut state = demo_state(true, ActiveView::AllItems);
        let none = Mods::default();
        // From the library root `]` opens the first top-level folder as a folder.
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Text("]".to_string()), none)
        ));
        assert_eq!(state.active_view, ActiveView::SetDetail);
        let first = state.active_folder.expect("a folder is open");
        assert!(state.sidebar_expanded.contains(&first));
        assert!(state.can_navigate_back());
        let bar = grid::bar_model(&state).expect("bar");
        assert_ne!(
            bar.kind,
            grid::BarKind::Root,
            "the bar follows the opened folder"
        );
        // `[` steps back through the siblings and stays in the folder view.
        assert!(global_shortcut(
            &mut state,
            &key_event(Key::Text("[".to_string()), none)
        ));
        assert_eq!(state.active_view, ActiveView::SetDetail);
        assert_ne!(state.active_folder, Some(first));
        for brace in ["}", "{"] {
            assert!(global_shortcut(
                &mut state,
                &key_event(Key::Text(brace.to_string()), none)
            ));
            assert_eq!(
                state.active_view,
                ActiveView::SetDetail,
                "{brace} stays in a folder view"
            );
            assert!(state.active_folder.is_some());
        }
    }

    #[test]
    fn undo_and_redo_chords_are_left_to_a_focused_text_field() {
        let ctrl = Mods {
            ctrl: true,
            ..Mods::default()
        };
        let ctrl_shift = Mods {
            ctrl: true,
            shift: true,
            ..Mods::default()
        };
        let cmd = Mods {
            cmd: true,
            ..Mods::default()
        };
        for (c, mods) in [
            ("z", ctrl),
            ("z", ctrl_shift),
            ("y", ctrl),
            ("z", cmd),
            ("y", cmd),
        ] {
            let event = key_event(Key::Command(c.chars().next().unwrap()), mods);
            let mut typing = DesktopState::default();
            assert!(
                !global_shortcut_with_focus(&mut typing, &event, true),
                "{c} with {mods:?} must stay with the focused text field"
            );
            let mut idle = DesktopState::default();
            assert!(
                global_shortcut_with_focus(&mut idle, &event, false),
                "{c} with {mods:?} is library undo / redo when nothing is being typed"
            );
        }
    }

    #[test]
    fn live_state_defers_its_first_query_until_the_waker_is_installed() {
        let (lib, dir) = crate::library::tests::seeded_library("b1-startup");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = live_state(Arc::new(lib), boot);
        // No inline scan on the UI thread before the window exists.
        assert!(state.waker.is_none());
        assert!(
            state.last_query.is_none(),
            "no query may start before on_setup"
        );
        assert!(state.store.is_empty());

        on_setup(&mut state, Arc::new(|| {}));
        // The query now runs off-thread with the waker attached to the store too, so chunks
        // past the first page can hydrate.
        assert!(state.waker.is_some());
        assert!(state.last_query.is_some());
        assert!(state.store.is_async(), "the store must have a waker");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while state.loading_query && std::time::Instant::now() < deadline {
            state.drain_live_query();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        state.drain_live_query();
        assert!(!state.loading_query, "the async query completes");
        assert!(!state.store.is_empty(), "the seeded library lists items");
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── Library management: shortcuts, dialogs, Trash view, drop-to-import ────────────

    fn live_shell(tag: &str) -> (DesktopState, std::path::PathBuf) {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            folders: boot.folders,
            folder_meta: boot.folder_meta,
            tag_catalog: boot.tag_catalog,
            total_items: boot.total_items,
            active_view: ActiveView::AllItems,
            ..DesktopState::default()
        };
        state.refresh_live_query();
        (state, dir)
    }

    fn ctrl(c: char, shift: bool) -> KeyEvent {
        key_event(
            Key::Command(c),
            Mods {
                cmd: true,
                ctrl: true,
                shift,
                ..Mods::default()
            },
        )
    }

    fn text_key(s: &str) -> KeyEvent {
        key_event(Key::Text(s.to_string()), Mods::default())
    }

    #[test]
    fn the_tag_menu_toggles_a_tag_across_the_whole_selection_in_one_undo_step() {
        let (mut s, dir) = live_shell("quick-tag");
        s.select_single(ItemId(1));
        let tag = s
            .apply_items_add_tag(&[ItemId(1)], "kyoto")
            .expect("the tag is created");
        let ids = vec![ItemId(1), ItemId(2), ItemId(3)];
        assert!(!s.all_have_tag(&ids, tag), "only item 1 has it");
        // Recently used: the tag just typed is already in the quick list, unchecked for the batch.
        assert_eq!(
            s.quick_tag_entries(&ids),
            vec![(tag, "kyoto".to_string(), false)]
        );

        let steps = s.undo.undo_len();
        s.quick_toggle_tag(&ids, tag);
        assert!(
            s.all_have_tag(&ids, tag),
            "added to the items that lacked it"
        );
        assert_eq!(
            s.undo.undo_len(),
            steps + 1,
            "one undoable step for the selection"
        );
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Added tag “kyoto” to 2 items")
        );
        // The mark needs the warm catalog; the entry itself is there either way.
        assert_eq!(s.quick_tag_entries(&ids)[0].1, "kyoto");

        // All have it: the same click removes it from every item.
        s.quick_toggle_tag(&ids, tag);
        assert!(
            !ids.iter().any(|id| s.all_have_tag(&[*id], tag)),
            "removed from all three"
        );
        assert_eq!(s.undo.undo_len(), steps + 2);
        assert!(s.undo_last_edit());
        assert!(s.all_have_tag(&ids, tag), "Undo puts it back on all three");

        // Pinned tags come first, whatever was used last, and Unpin takes them out.
        let other = s.apply_items_add_tag(&[ItemId(4)], "maid").expect("tag");
        s.toggle_pinned_tag(tag);
        let names: Vec<String> = s.quick_tag_entries(&ids).into_iter().map(|e| e.1).collect();
        assert_eq!(names, ["kyoto", "maid"]);
        assert!(s.is_pinned_tag(tag) && !s.is_pinned_tag(other));
        s.toggle_pinned_tag(tag);
        assert!(!s.is_pinned_tag(tag));
        assert_eq!(
            s.quick_tag_entries(&ids)[0].1,
            "maid",
            "the most recent tag leads once nothing is pinned"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn quick_tags_belong_to_their_library_and_the_menu_never_scans_a_huge_selection() {
        let (mut s, dir) = live_shell("quick-tag-lib");
        let tag = s.apply_items_add_tag(&[ItemId(1)], "kyoto").expect("tag");
        s.toggle_pinned_tag(tag);
        assert!(s.is_pinned_tag(tag));
        // Another library does not see this one's pins or recents, even when the same tag id
        // names something else there.
        let first_key = s.quick_tags_key();
        s.prefs.quick_tags.insert(
            "another-library.db".to_string(),
            crate::state::QuickTags::default(),
        );
        let saved = s.prefs.quick_tags.clone();
        let other = live_shell("quick-tag-lib-b");
        let mut t = other.0;
        t.prefs.quick_tags = saved;
        assert_ne!(t.quick_tags_key(), first_key);
        assert!(
            t.quick_tag_entries(&[ItemId(1)]).is_empty(),
            "no entries from the other library"
        );
        assert!(!t.is_pinned_tag(tag));
        // A selection above the check limit lists the tags without marks (and without a scan).
        let many: Vec<ItemId> = (0..crate::state::QUICK_TAG_CHECK_ITEMS as u32 + 1)
            .map(|i| ItemId(i + 1))
            .collect();
        let entries = s.quick_tag_entries(&many);
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].2);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other.1);
    }

    #[test]
    fn toggling_a_tag_works_for_a_huge_selection_on_a_cold_catalog() {
        let (mut s, dir) = live_shell("quick-tag-huge");
        let tag = s
            .apply_items_add_tag(&[ItemId(1), ItemId(2), ItemId(3)], "kyoto")
            .expect("tag");
        // Everything has it (a selection past the check limit, ids that do not exist are
        // ignored by the library): the click removes it instead of doing nothing.
        let ids = vec![ItemId(1), ItemId(2), ItemId(3)];
        assert_eq!(
            s.apply_items_add_tag_id(&ids, tag),
            Some(0),
            "nothing left to add"
        );
        let steps = s.undo.undo_len();
        s.quick_toggle_tag(&ids, tag);
        assert!(!s.all_have_tag(&ids, tag), "removed from all three");
        assert_eq!(s.undo.undo_len(), steps + 1);
        s.quick_toggle_tag(&ids, tag);
        assert!(s.all_have_tag(&ids, tag), "and the next click adds it back");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn quick_toasts_never_take_over_a_filter_link() {
        let (mut s, dir) = live_shell("toast-link");
        s.status_toast = Some("Tag filter: kyoto".to_string());
        s.status_toast_filter = Some(crate::state::ToastFilterLink::Tag(phoenix_core::TagId(3)));
        s.apply_items_favourite(&[ItemId(1)], true);
        assert!(
            s.status_toast_filter.is_none(),
            "the favorite toast is its own toast"
        );
        assert_eq!(s.status_toast.as_deref(), Some("Added to favorites"));
        s.tick_status_toast(10.0);
        assert!(s.tick_status_toast(100.0), "and it dismisses itself");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_add_tag_dialog_autocompletes_empty_tags_and_creates_new_ones_on_the_last_row() {
        let (mut s, dir) = live_shell("add-tag-dialog");
        s.select_single(ItemId(2));
        s.multi_selection.insert(ItemId(3));
        // A new empty tag, as the Broken group's are.
        let lib = s.live_library.clone().expect("live");
        let created = lib
            .batch_add_tag(&[ItemId(5)], "broken: extra limb", 1)
            .expect("tag");
        lib.batch_remove_tag(&[ItemId(5)], created)
            .expect("now empty");
        s.reload_tag_catalog_async();
        s.open_dialog(dialogs::Dialog::AddTag);
        s.dialog_text = "bro".to_string();
        let rows = s.dialog_rows();
        assert_eq!(
            rows[0].title, "broken: extra limb",
            "an item-less tag is offered"
        );
        assert_eq!(rows.last().unwrap().target, dialogs::PickTarget::CreateTag);
        // Enter on the highlighted tag adds it to the whole selection.
        assert!(s.dialog_confirm());
        let tag = s.tag_id_by_name("broken: extra limb").unwrap();
        assert!(s.all_have_tag(&[ItemId(2), ItemId(3)], tag));
        assert!(s.dialog.is_none());
        // Typing an unknown name and picking the create row makes the tag.
        s.open_dialog(dialogs::Dialog::AddTag);
        s.dialog_text = "totally new".to_string();
        let rows = s.dialog_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target, dialogs::PickTarget::CreateTag);
        assert!(s.dialog_confirm());
        let fresh = s.tag_id_by_name("totally new").expect("created");
        assert!(s.all_have_tag(&[ItemId(2), ItemId(3)], fresh));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn undo_redo_shortcuts_work_with_either_redo_chord() {
        let (mut s, dir) = live_shell("shortcut-undo");
        s.select_single(ItemId(1));
        assert!(global_shortcut(&mut s, &text_key("3")));
        assert_eq!(s.item_by_id(ItemId(1)).map(|r| r.rating), Some(3));
        assert!(global_shortcut(&mut s, &ctrl('z', false)));
        assert_eq!(s.item_by_id(ItemId(1)).map(|r| r.rating), Some(0));
        assert!(
            global_shortcut(&mut s, &ctrl('z', true)),
            "Ctrl+Shift+Z redoes"
        );
        assert_eq!(s.item_by_id(ItemId(1)).map(|r| r.rating), Some(3));
        assert!(global_shortcut(&mut s, &ctrl('z', false)));
        assert!(global_shortcut(&mut s, &ctrl('y', false)), "Ctrl+Y redoes");
        assert_eq!(s.item_by_id(ItemId(1)).map(|r| r.rating), Some(3));
        // Also reported as typed text with the modifiers held.
        let typed = key_event(
            Key::Text("Z".to_string()),
            Mods {
                ctrl: true,
                shift: true,
                ..Mods::default()
            },
        );
        assert!(global_shortcut(&mut s, &ctrl('z', false)));
        assert!(global_shortcut(&mut s, &typed));
        assert_eq!(s.item_by_id(ItemId(1)).map(|r| r.rating), Some(3));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn letter_shortcuts_open_quick_move_and_the_cheat_sheet_and_wait_while_a_dialog_is_open() {
        let (mut s, dir) = live_shell("shortcut-dialogs");
        s.clear_selection();
        assert!(global_shortcut(&mut s, &text_key("m")));
        assert!(s.dialog.is_none(), "nothing selected: nothing to move");
        assert_eq!(s.status_toast.as_deref(), Some("Select items first"));
        s.select_single(ItemId(2));
        assert!(global_shortcut(&mut s, &text_key("M")));
        assert_eq!(s.dialog, Some(dialogs::Dialog::QuickMove));
        // While a dialog owns the keyboard, letters do nothing and Escape closes it.
        assert!(!global_shortcut(&mut s, &text_key("l")));
        assert!(!s.selected_item_detail.as_ref().is_some_and(|d| d.favourite));
        assert!(!global_shortcut(
            &mut s,
            &key_event(Key::Delete, Mods::default())
        ));
        assert!(
            s.live_library.as_ref().unwrap().trashed_ids().is_empty(),
            "Delete never reaches the grid behind a dialog"
        );
        assert!(global_shortcut(
            &mut s,
            &key_event(Key::Escape, Mods::default())
        ));
        assert!(s.dialog.is_none());
        assert!(global_shortcut(&mut s, &text_key("?")));
        assert_eq!(s.dialog, Some(dialogs::Dialog::Shortcuts));
        s.close_dialog();
        // Ctrl+Shift+E opens Export for a selection.
        assert!(global_shortcut(&mut s, &ctrl('e', true)));
        assert_eq!(s.dialog, Some(dialogs::Dialog::Export));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_about_dialog_swallows_every_key_so_delete_cannot_trash_the_hidden_selection() {
        let (mut s, dir) = live_shell("about-keys");
        s.select_single(ItemId(2));
        s.app_menu.about_open = true;
        let mut tx = rune::Tx::default();
        for event in [
            key_event(Key::Delete, Mods::default()),
            text_key("l"),
            key_event(Key::Enter, Mods::default()),
        ] {
            assert!(on_key(&mut s, &event, &mut tx), "swallowed: {event:?}");
        }
        assert!(
            s.live_library.as_ref().unwrap().trashed_ids().is_empty(),
            "Delete never reaches the grid behind About"
        );
        assert_eq!(
            s.selected_item,
            Some(ItemId(2)),
            "the selection is untouched"
        );
        assert!(s.app_menu.about_open, "only Escape closes it");
        assert!(on_key(
            &mut s,
            &key_event(Key::Escape, Mods::default()),
            &mut tx
        ));
        assert!(!s.app_menu.about_open);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_trashes_the_whole_selection_in_one_batch_and_is_inert_inside_the_trash() {
        let (mut s, dir) = live_shell("shortcut-delete");
        s.select_all_items();
        assert_eq!(s.multi_selection.len(), 7);
        assert!(global_shortcut(
            &mut s,
            &key_event(Key::Delete, Mods::default())
        ));
        assert_eq!(s.live_library.as_ref().unwrap().trashed_ids().len(), 7);
        assert_eq!(s.undo.undo_len(), 1, "one Undo step for the batch");
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Moved 7 items to Suzaku Trash (source files untouched)")
        );
        assert!(s.undo_last_edit());
        assert!(s.live_library.as_ref().unwrap().trashed_ids().is_empty());
        // Inside the Trash, Delete never destroys anything.
        s.apply_items_trash(&[ItemId(1)]);
        crate::sidebar::open_trash(&mut s);
        s.select_single(ItemId(1));
        assert!(global_shortcut(
            &mut s,
            &key_event(Key::Delete, Mods::default())
        ));
        assert_eq!(
            s.live_library.as_ref().unwrap().trashed_ids(),
            vec![ItemId(1)]
        );
        assert!(s.status_toast.as_deref().unwrap().contains("Empty Trash"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_trash_view_shows_restore_and_empty_actions_and_they_work() {
        let (mut s, dir) = live_shell("trash-ui");
        s.apply_items_trash(&[ItemId(1), ItemId(2), ItemId(3)]);
        s.dismiss_status_toast();
        crate::sidebar::open_trash(&mut s);
        s.select_single(ItemId(1));
        let mut rt = runtime(s);
        rt.frame(0.0);
        for key in [
            "trash-bar",
            "trash-restore-selected",
            "trash-restore-all",
            "trash-empty",
        ] {
            assert!(live(&rt, key), "{key} is in the Trash view");
        }
        assert!(
            rt.presented("smart-trash-count").is_some(),
            "the sidebar badge counts the trash"
        );

        click(&mut rt, "trash-restore-selected");
        assert_eq!(
            rt.state.live_library.as_ref().unwrap().trashed_ids(),
            vec![ItemId(2), ItemId(3)]
        );
        click(&mut rt, "trash-empty");
        assert_eq!(rt.state.dialog, Some(dialogs::Dialog::EmptyTrash));
        assert!(live(&rt, "dialog-panel") && live(&rt, "dialog-primary"));
        assert_eq!(
            rt.state.live_library.as_ref().unwrap().trashed_ids().len(),
            2,
            "the dialog deletes nothing by itself"
        );
        click(&mut rt, "dialog-cancel");
        assert!(rt.state.dialog.is_none());
        assert_eq!(
            rt.state.live_library.as_ref().unwrap().trashed_ids().len(),
            2
        );
        click(&mut rt, "trash-restore-all");
        assert!(
            rt.state
                .live_library
                .as_ref()
                .unwrap()
                .trashed_ids()
                .is_empty()
        );
        // With nothing left in the Trash the buttons are inert.
        let toast = rt.state.status_toast.clone();
        click(&mut rt, "trash-restore-all");
        click(&mut rt, "trash-empty");
        assert_eq!(rt.state.status_toast, toast);
        assert!(
            rt.state.dialog.is_none(),
            "Empty Trash does not open on an empty Trash"
        );

        // Outside the Trash view the bar is gone.
        rt.state.trash_view = false;
        rt.state.refresh_live_query();
        rt.invalidate();
        rt.frame(0.0);
        assert!(!live(&rt, "trash-bar"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_trash_from_the_dialog_button_deletes_after_confirmation() {
        let (mut s, dir) = live_shell("trash-empty-ui");
        s.apply_items_trash(&[ItemId(1)]);
        s.open_dialog(dialogs::Dialog::EmptyTrash);
        let mut rt = runtime(s);
        rt.frame(0.0);
        click(&mut rt, "dialog-primary");
        assert!(rt.state.dialog.is_none());
        assert!(
            rt.state
                .live_library
                .as_ref()
                .unwrap()
                .trashed_ids()
                .is_empty()
        );
        assert_eq!(
            rt.state
                .live_library
                .as_ref()
                .unwrap()
                .library_counts()
                .total_items,
            6
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn f2_uses_the_inspector_for_one_item_and_a_preview_for_a_batch() {
        let mut s = demo_state(true, ActiveView::SetDetail);
        let first = s.store.first_id().unwrap();
        let second = s.store.get(1).unwrap().id;
        s.select_single(first);
        let f2 = key_event(Key::Function(2), Mods::default());
        assert!(global_shortcut(&mut s, &f2));
        assert!(s.inspector_editing_name);
        s.toggle_select(second);
        assert!(!global_shortcut_with_focus(&mut s, &f2, true));
        assert!(s.dialog.is_none());
        assert!(global_shortcut(&mut s, &f2));
        assert_eq!(s.dialog, Some(dialogs::Dialog::BatchRename));
        let mut rt = runtime(s);
        rt.frame(0.0);
        assert_finite_layout(&rt, "batch rename");
        assert!(live(&rt, "rename-preview-0"));
        click(&mut rt, "dialog-close");
        assert!(rt.state.dialog.is_none());
    }

    #[test]
    fn dialogs_render_and_dismiss_with_escape_or_the_close_key() {
        for (index, dialog) in [
            dialogs::Dialog::RenameFolder(FolderId(2)),
            dialogs::Dialog::DeleteFolder(FolderId(2)),
            dialogs::Dialog::MoveFolder(FolderId(2)),
            dialogs::Dialog::QuickMove,
            dialogs::Dialog::EmptyTrash,
            dialogs::Dialog::Export,
            dialogs::Dialog::Shortcuts,
            dialogs::Dialog::ImportPaths,
        ]
        .into_iter()
        .enumerate()
        {
            let (mut s, dir) = live_shell(&format!("dialog-render-{index}"));
            s.select_single(ItemId(1));
            s.open_dialog(dialog);
            let mut rt = runtime(s);
            rt.frame(0.0);
            assert_finite_layout(&rt, &format!("{dialog:?}"));
            assert!(live(&rt, "dialog-panel"), "{dialog:?} renders");
            click(&mut rt, "dialog-close");
            assert!(rt.state.dialog.is_none(), "{dialog:?} closes");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn files_dropped_on_the_window_are_imported_and_the_hover_veil_shows() {
        let (s, dir) = live_shell("drop-import");
        let src = dir.join("dropped");
        std::fs::create_dir_all(&src).unwrap();
        let mut img = image::RgbImage::new(5, 5);
        for px in img.pixels_mut() {
            *px = image::Rgb([200, 30, 30]);
        }
        img.save(src.join("dropped.png")).unwrap();
        let mut rt = runtime(s);
        rt.frame(0.0);
        assert_eq!(rt.state.total_items, 7);
        rt.drop_files(vec![src.join("dropped.png")], Some((700.0, 400.0)));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.total_items, 8, "the dropped file was imported");
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .starts_with("Imported 1 file")
        );
        assert!(!live(&rt, "drop-overlay"));
        rt.state.drop_hover = true;
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            live(&rt, "drop-overlay"),
            "the veil appears while files hover"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_buttons_exist_in_the_header_and_the_sidebar() {
        let (s, dir) = live_shell("import-buttons");
        let mut rt = runtime(s);
        rt.frame(0.0);
        assert!(live(&rt, "sidebar-import"), "sidebar Import button");
        assert!(live(&rt, "sidebar-pair"), "sidebar Pair button");
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── End to end through the runtime's key routing and file dialogs ─────────────────

    /// A runtime with the app's `on_key` installed, as `AppSpec` does in the real window.
    fn keyed_runtime(state: DesktopState) -> Runtime<DesktopState> {
        let mut rt = runtime(state);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    #[test]
    fn z_reaches_the_loupe_after_the_search_field_had_focus() {
        let mut rt = keyed_runtime(demo_state(true, ActiveView::SetDetail));
        click(&mut rt, "header-search-input");
        rt.frame(0.0);
        let focused_search = rt.presented_focus_key() == Some("header-search-input");
        // Opening the lightbox over the shell (as a double-click on a tile does).
        rt.state.viewer_open = true;
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt.key(key_event(Key::Text("z".into()), Mods::default()));
        rt.frame(0.0);
        assert!(focused_search, "the search field had focus first");
        assert!(
            rt.state.viewer_loupe_active,
            "Z toggles the loupe instead of typing into the hidden search field (query {:?})",
            rt.state.search_query
        );
    }

    #[test]
    fn shift_z_shape_toggle_never_fires_while_typing() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_pane_open = true;
        let before = state.prefs.viewer_loupe_square;
        let shift_z = key_event(
            Key::Text("Z".into()),
            Mods {
                shift: true,
                ..Mods::default()
            },
        );
        assert!(!global_shortcut_with_focus(&mut state, &shift_z, true));
        assert_eq!(state.prefs.viewer_loupe_square, before);
    }

    fn press(rt: &mut Runtime<DesktopState>, key: Key, shift: bool) {
        rt.key(key_event(
            key,
            Mods {
                ctrl: true,
                cmd: true,
                shift,
                ..Mods::default()
            },
        ));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn a_focused_text_field_keeps_ctrl_z_and_ctrl_i_for_itself() {
        let (mut s, dir) = live_shell("keys-focus");
        s.select_single(ItemId(1));
        s.apply_item_rating(ItemId(1), 4);
        let mut rt = keyed_runtime(s);
        assert_eq!(rt.state.undo.undo_len(), 1);

        // Focus the search field: Ctrl+Z / Ctrl+Y / Ctrl+I belong to the field, not the library.
        click(&mut rt, "header-search-input");
        press(&mut rt, Key::Command('z'), false);
        press(&mut rt, Key::Command('y'), false);
        press(&mut rt, Key::Command('i'), false);
        assert_eq!(
            rt.state.undo.undo_len(),
            1,
            "no library edit was undone or redone"
        );
        assert!(!rt.state.undo.can_redo());
        assert!(
            rt.file_dialog().is_none(),
            "Ctrl+I in a text field does not open the importer"
        );
        assert_eq!(rt.state.item_by_id(ItemId(1)).map(|r| r.rating), Some(4));

        // With focus elsewhere the same chord undoes the edit.
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        rt.state.dialog = None;
        let (x, y) = rt.find("grid-canvas").expect("grid");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        press(&mut rt, Key::Command('z'), false);
        assert_eq!(rt.state.item_by_id(ItemId(1)).map(|r| r.rating), Some(0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_buttons_and_ctrl_i_open_the_file_picker_and_the_answer_imports() {
        let (s, dir) = live_shell("import-dialog");
        let src = dir.join("pick");
        std::fs::create_dir_all(&src).unwrap();
        let mut img = image::RgbImage::new(5, 5);
        for px in img.pixels_mut() {
            *px = image::Rgb([20, 200, 30]);
        }
        img.save(src.join("picked.png")).unwrap();
        let mut rt = keyed_runtime(s);

        for how in ["ctrl-i", "sidebar"] {
            match how {
                "ctrl-i" => press(&mut rt, Key::Command('i'), false),
                _ => click(&mut rt, "sidebar-import"),
            }
            let (kind, _) = rt
                .file_dialog()
                .unwrap_or_else(|| panic!("{how} opened the picker"));
            assert_eq!(kind, rune::FileDialogKind::Open, "{how}");
            assert!(rt.file_dialog_multiple(), "{how}: several files at once");
            if how != "sidebar" {
                rt.resolve_file_dialog_files(None).unwrap(); // cancelled: nothing happens
                rt.frame(0.0);
                assert_eq!(rt.state.total_items, 7);
            }
        }
        rt.resolve_file_dialog_files(Some(vec![src.join("picked.png")]))
            .unwrap();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.total_items, 8, "the picked file was imported");
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .starts_with("Imported 1 file")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn image_export_options_reset_and_a_stale_picker_cannot_export_other_items() {
        let (mut s, dir) = live_shell("export-images-ui");
        s.select_all_items();
        s.open_dialog(dialogs::Dialog::Export);
        let mut rt = keyed_runtime(s);
        for key in [
            "export-images",
            "image-jpg",
            "jpeg-85",
            "size-2048",
            "image-gps",
        ] {
            click(&mut rt, key);
            assert!(
                rt.state.image_export.is_some(),
                "options closed after {key}"
            );
            // Let the panel resize before targeting controls on the next row.
            for _ in 0..15 {
                rt.frame(1.0 / 60.0);
            }
        }
        let options = rt.state.image_export.unwrap();
        assert_eq!(options.format, Some(crate::edit_render::OutFormat::Jpeg));
        assert_eq!(
            (options.quality, options.max_edge, options.remove_location),
            (85, Some(2048), true)
        );
        click(&mut rt, "images-save");
        assert_eq!(rt.file_dialog().unwrap().0, rune::FileDialogKind::Folder);
        rt.state.select_single(ItemId(1));
        let out = dir.join("stale");
        rt.resolve_file_dialog(Some(out.clone())).unwrap();
        rt.frame(0.0);
        assert!(!out.exists());
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap()
                .contains("cancelled")
        );
        rt.state.open_dialog(dialogs::Dialog::Export);
        assert!(rt.state.image_export.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_dialog_buttons_open_the_right_dialog_and_write_the_chosen_file() {
        let (mut s, dir) = live_shell("export-dialog");
        s.select_all_items();
        let mut rt = keyed_runtime(s);
        press(&mut rt, Key::Command('e'), true);
        assert_eq!(rt.state.dialog, Some(dialogs::Dialog::Export));

        click(&mut rt, "export-csv");
        let (kind, _) = rt.file_dialog().expect("a Save dialog");
        assert_eq!(kind, rune::FileDialogKind::Save);
        let csv = dir.join("out.csv");
        rt.resolve_file_dialog(Some(csv.clone())).unwrap();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            std::fs::read_to_string(&csv).unwrap().lines().count(),
            8,
            "header + 7 items"
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .starts_with("Exported 7 items")
        );

        rt.state.open_dialog(dialogs::Dialog::Export);
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "export-files");
        let (kind, _) = rt.file_dialog().expect("a folder dialog");
        assert_eq!(kind, rune::FileDialogKind::Folder);
        rt.resolve_file_dialog(None).unwrap();
        rt.frame(0.0);

        rt.state.open_dialog(dialogs::Dialog::Export);
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "export-markdown");
        let md = dir.join("out.md");
        rt.resolve_file_dialog(Some(md.clone())).unwrap();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            std::fs::read_to_string(&md)
                .unwrap()
                .starts_with("# Suzaku export")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_and_sync_entry_points_open_a_source_list_that_alone_names_eagle() {
        // Import: the list's Eagle entry opens the folder picker.
        let mut rt = runtime(demo_state(true, ActiveView::AllItems));
        rt.frame(0.0);
        rt.state.open_dialog(dialogs::Dialog::ImportSources);
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "app-source-eagle");
        assert!(
            rt.state.dialog.is_none(),
            "the list closes once a source is picked"
        );
        let (kind, _) = rt.file_dialog().expect("a folder dialog");
        assert_eq!(kind, rune::FileDialogKind::Folder);
        rt.resolve_file_dialog(None).unwrap();

        // Sync: nothing to pick without an imported library.
        rt.state.open_dialog(dialogs::Dialog::SyncSources);
        rt.invalidate();
        rt.frame(0.0);
        assert!(rt.presented("app-source-eagle").is_none());
        assert!(rt.presented("dialog-cancel").is_some());
        rt.state.close_dialog();
        // With one, Eagle is listed and starts the sync.
        rt.state.live_library = Some(crate::state::test_adopted_eagle_library("source-list"));
        rt.state.open_dialog(dialogs::Dialog::SyncDestinations);
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "app-destination-eagle");
        assert_eq!(rt.state.dialog, Some(dialogs::Dialog::SyncToEagle));
        assert!(matches!(
            rt.state.eagle_writeback.stage,
            crate::eagle_writeback::Stage::Planning
        ));
        rt.state.writeback_cancel();
        rt.state.close_dialog();
        rt.state.open_dialog(dialogs::Dialog::SyncSources);
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "app-source-eagle");
        assert!(rt.state.dialog.is_none());
        assert!(rt.state.eagle_sync_job.is_some() || rt.state.status_toast.is_some());
    }

    #[test]
    fn app_sources_dialog_exposes_pureref_board_import_alongside_eagle() {
        let (s, dir) = live_shell("app-sources-pureref");
        let mut rt = runtime(s);
        rt.frame(0.0);
        rt.state.open_dialog(dialogs::Dialog::ImportSources);
        rt.invalidate();
        rt.frame(0.0);

        assert!(rt.presented("app-source-eagle").is_some());
        assert!(rt.presented("app-source-pureref").is_some());

        click(&mut rt, "app-source-pureref");
        assert!(
            rt.state.dialog.is_none(),
            "picking PureRef closes ImportSources dialog"
        );
        let (kind, opts) = rt.file_dialog().expect("opens file picker for .pur");
        assert_eq!(kind, rune::FileDialogKind::Open);
        assert!(
            opts.filters
                .iter()
                .any(|(_, exts)| exts.iter().any(|e| e == "pur")),
            "expected .pur filter, got {:?}",
            opts.filters
        );
        rt.resolve_file_dialog(None).unwrap();

        // Read-Only Mode disables the PureRef button visually and prevents opening the picker.
        rt.state.prefs.read_only_mode = true;
        rt.state.open_dialog(dialogs::Dialog::ImportSources);
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "app-source-pureref");
        assert!(rt.file_dialog().is_none(), "blocked in Read-Only Mode");
        assert_eq!(
            rt.state.dialog,
            Some(dialogs::Dialog::ImportSources),
            "disabled PureRef button does not dismiss dialog on click"
        );

        drop(rt);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_text_field_key_list_covers_every_text_input_in_the_sources() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = 0;
        for entry in std::fs::read_dir(&src).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // A key held in a constant (`INPUT_KEY`) is resolved through the constants of the
            // same file, so such fields cannot slip past the scan.
            let consts: Vec<(String, String)> = text
                .lines()
                .filter_map(|line| {
                    let line = line.trim();
                    let rest = line
                        .strip_prefix("pub(crate) const ")
                        .or_else(|| line.strip_prefix("const "))?;
                    let (name, value) = rest.split_once(": &str = \"")?;
                    Some((name.to_string(), value.trim_end_matches("\";").to_string()))
                })
                .collect();
            for (at, _) in text.match_indices("text_input(&") {
                // This test's own string literals mention the pattern.
                if text[..at].ends_with('"') {
                    continue;
                }
                let window = &text[at..(at + 220).min(text.len())];
                if let Some(start) = window.find(".key(")
                    && !window[start..].starts_with(".key(\"")
                {
                    let rest = &window[start + 5..];
                    let name = rest[..rest.find(')').unwrap_or(0)].trim();
                    if let Some((_, value)) = consts.iter().find(|(n, _)| n == name) {
                        assert!(
                            is_text_field_key(value),
                            "{value} ({name} in {}) is a text field missing from TEXT_FIELD_KEYS",
                            path.display()
                        );
                        found += 1;
                    }
                    continue;
                }
                let window = &text[at..(at + 220).min(text.len())];
                let Some(start) = window.find(".key(\"") else {
                    continue;
                };
                let rest = &window[start + 6..];
                let key = &rest[..rest.find('"').unwrap()];
                assert!(
                    is_text_field_key(key),
                    "{key} ({}) is a text field missing from TEXT_FIELD_KEYS",
                    path.display()
                );
                found += 1;
            }
        }
        assert!(found >= 10, "the scan found {found} text inputs");
    }

    #[test]
    fn viewer_font_sample_input_focused_typing_and_escape_precedence() {
        assert!(
            is_text_field_key("viewer-font-sample-input"),
            "viewer-font-sample-input must be registered in TEXT_FIELD_KEYS"
        );
        let mut state = demo_state(false, ActiveView::SetDetail);
        // Seed a font item in the window and open it in the lightbox viewer.
        let dir = tempfile::tempdir().expect("tempdir");
        let font_path = dir.path().join("sample.ttf");
        std::fs::write(&font_path, b"not-rendered-needed-only-for-ext").expect("write");
        let mut item = state.store.get(0).expect("demo item").clone();
        item.kind = phoenix_core::MediaKind::Other;
        item.ext = "ttf".into();
        let id = item.id;
        state.set_window_items(vec![item]);
        state.item_media_paths.insert(id, (font_path, 0));
        state.select_single(id);
        state.viewer_open = true;
        state.viewer_fullscreen = true;
        let dark_before = state.dark;

        let mut rt = keyed_runtime(state);

        // Focus the font sample input and type characters that double as global/viewer shortcuts
        // (Space, f, t, l). None of those shortcuts may fire while typing.
        click(&mut rt, "viewer-font-sample-input");
        for ch in ["a", " ", "f", "t", "l"] {
            rt.key(key_event(Key::Text(ch.into()), Mods::default()));
            rt.frame(0.0);
        }
        assert!(
            rt.state.viewer_open,
            "typing Space/shortcuts must keep viewer open"
        );
        assert!(
            rt.state.viewer_fullscreen,
            "typing 'f' in sample input must not exit fullscreen"
        );
        assert_eq!(
            rt.state.dark, dark_before,
            "typing 't' in sample input must not toggle theme"
        );
        assert_eq!(rt.state.viewer_font_sample_edit.text, "a ftl");

        // Escape precedence while focused in the font sample input:
        // 1st Escape blurs the text input (keeping fullscreen & viewer open),
        // 2nd Escape exits fullscreen (keeping viewer open),
        // 3rd Escape closes the viewer cleanly.
        assert_eq!(rt.presented_focus_key(), Some("viewer-font-sample-input"));
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert_eq!(
            rt.presented_focus_key(),
            None,
            "1st Escape must blur the focused sample input"
        );
        assert!(rt.state.viewer_open && rt.state.viewer_fullscreen);

        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(
            rt.state.viewer_open && !rt.state.viewer_fullscreen,
            "2nd Escape must exit fullscreen while keeping viewer open"
        );

        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(!rt.state.viewer_open, "3rd Escape must close the viewer");
    }

    // ── Exhaustive Automated UX & Geometry Audit Suite ───────────────────────────────────────

    fn rects_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] < b[0] + b[2] - 0.5
            && a[0] + a[2] > b[0] + 0.5
            && a[1] < b[1] + b[3] - 0.5
            && a[1] + a[3] > b[1] + 0.5
    }

    #[test]
    fn ux_audit_filter_bar_never_clips_add_filter_or_clear_and_removes_active_tag_in_one_click() {
        for width in [1024.0_f32, 1280.0, 1440.0, 1920.0] {
            let mut state = demo_state(true, ActiveView::SetDetail);
            state.filter.tags = vec![phoenix_core::TagPredicate::Has(phoenix_core::TagId(1))];
            let mut rt = Runtime::new(state, view, (width, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);

            let panel = rect(&rt, "main-panel");
            let panel_right = panel[0] + panel[2];
            for key in [
                "filter-active-tag-0",
                "filter-chip-add",
                "header-filter-reset",
            ] {
                let r = rect(&rt, key);
                assert!(
                    r[0] >= panel[0] - 0.5 && r[0] + r[2] <= panel_right + 0.5,
                    "at {width}px: {key} {r:?} clips outside main-panel {panel:?}"
                );
            }

            // Clicking the active tag pill removes that tag filter in one click!
            click(&mut rt, "filter-active-tag-0");
            assert!(
                rt.state.filter.tags.is_empty(),
                "clicking active tag pill must remove the filtered tag"
            );
        }
    }

    #[test]
    fn ux_audit_subfolders_strip_with_109_children_keeps_show_all_inside_panel_and_expands() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        let parent_id = state.active_folder.expect("active folder");
        for i in 0..109u32 {
            state.folders.push(phoenix_core::Folder {
                id: FolderId(10_000 + i),
                eagle_id: None,
                parent_id: Some(parent_id),
                name: format!("aery tiefling - set {i:03}"),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: i as i32,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 60,
                eagle_extra_json: None,
            });
        }
        state.touch_folder_tree();

        let mut rt = Runtime::new(state, view, (1280.0, 820.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let panel = rect(&rt, "main-panel");
        let toggle = rect(&rt, "subfolder-expand-toggle");
        assert!(
            toggle[0] >= panel[0] && toggle[0] + toggle[2] <= panel[0] + panel[2] + 0.5,
            "Show all 109 button {toggle:?} must stay strictly inside main-panel {panel:?}"
        );

        // Subfolders start expanded by default (Eagle stacked cards); clicking toggles collapse/expand.
        assert!(rt.state.subfolders_expanded);
        assert!(rt.presented("subfolder-expanded-scroll").is_some());
        click(&mut rt, "subfolder-expand-toggle");
        assert!(!rt.state.subfolders_expanded);
        click(&mut rt, "subfolder-expand-toggle");
        assert!(rt.state.subfolders_expanded);
        assert!(rt.presented("subfolder-expanded-scroll").is_some());
    }

    #[test]
    fn ux_audit_toast_never_overlaps_floating_island_or_viewer_chrome() {
        // 1. Grid shell: toast + sibling creator/set navigator island.
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.status_toast = Some("Slideshow started (3s)".to_string());
        let mut rt = Runtime::new(state, view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let toast = rect(&rt, "status-toast");
        if let Some((island, _)) = rt.presented("creator-nav") {
            assert!(
                !rects_overlap(toast, island),
                "status-toast {toast:?} must never overlap creator-nav {island:?}"
            );
        }

        // 2. Grid shell: toast + multi-selection command island.
        rt.state.multi_selection.insert(ItemId(1));
        rt.state.multi_selection.insert(ItemId(2));
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let toast = rect(&rt, "status-toast");
        let sel_island = rect(&rt, "selection-island");
        assert!(
            !rects_overlap(toast, sel_island),
            "status-toast {toast:?} must never overlap selection-island {sel_island:?}"
        );

        // 3. Viewer: toast + filmstrip + video transport capsule.
        let mut vstate = demo_state(true, ActiveView::SetDetail);
        vstate.viewer_open = true;
        vstate.status_toast = Some("+10s · 0:20 / 2:00".to_string());
        let mut vrt = Runtime::new(vstate, view, (1440.0, 900.0), Env::new(true, 1.0));
        vrt.frame(0.0);
        vrt.frame(1.0 / 60.0);
        let vtoast = rect(&vrt, "status-toast");
        if let Some((film, _)) = vrt.presented("viewer-filmstrip") {
            assert!(
                !rects_overlap(vtoast, film),
                "viewer toast {vtoast:?} must never overlap filmstrip {film:?}"
            );
        }
    }

    #[test]
    fn ux_audit_justified_grid_images_never_clip_past_main_panel() {
        for (width, inspector, collapsed) in [
            (1024.0_f32, true, false),
            (1280.0, true, false),
            (1440.0, true, false),
            (1440.0, false, false),
            (1440.0, true, true),
        ] {
            let state = DesktopState {
                inspector_open: inspector,
                sidebar_collapsed: collapsed,
                ..demo_state(true, ActiveView::SetDetail)
            };
            let mut rt = Runtime::new(state, view, (width, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
            let panel = rect(&rt, "main-panel");
            let mut checked = 0;
            for el in rt.elements() {
                if let Some(key) = el.key.as_deref()
                    && key.starts_with("item-cover-")
                    && !el.exiting
                {
                    let r = el.rect;
                    assert!(
                        r[0] >= panel[0] - 0.5 && r[0] + r[2] <= panel[0] + panel[2] + 0.5,
                        "at {width} (insp={inspector}, collapsed={collapsed}): {key} {r:?} clips outside main-panel {panel:?}"
                    );
                    checked += 1;
                }
            }
            assert!(checked > 0, "at least one item tile checked at {width}");
        }
    }

    /// Lets the double-click window pass and applies the viewer click that waited for it.
    fn wait_out_viewer_tap(rt: &mut Runtime<DesktopState>) {
        std::thread::sleep(std::time::Duration::from_secs_f64(
            tap_debounce::TAP_WINDOW.as_secs_f64() + 0.05,
        ));
        viewer::tick_chrome_tap(&mut rt.state);
        rt.invalidate();
        rt.frame(0.0);
    }

    #[test]
    fn ux_audit_fullscreen_ui_toggles_open_and_closed_bidirectionally() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_open = true;
        state.viewer_fullscreen = true;
        state.viewer_chrome_hidden = true;
        let mut rt = Runtime::new(state, view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.set_full_screen(true);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        assert!(rt.presented("viewer-chrome-hint").is_none());
        assert!(rt.presented("viewer-top-bar").is_none());

        // Click #1: reveals controls cleanly (once the double-click window has passed).
        click(&mut rt, "viewer-media");
        wait_out_viewer_tap(&mut rt);
        assert!(!rt.state.viewer_chrome_hidden);
        assert!(rt.presented("viewer-top-bar").is_some());

        // Click #2: hides controls cleanly again (never trapped open!).
        click(&mut rt, "viewer-media");
        wait_out_viewer_tap(&mut rt);
        rt.frame(1.0);
        assert!(rt.state.viewer_chrome_hidden);
        assert!(rt.presented("viewer-top-bar").is_none());
    }

    #[test]
    fn video_keeps_ratings_inspector_favorite_help_and_custom_keys() {
        use crate::state::{KeyChord, ShortcutAction};
        let mut state = demo_state(true, ActiveView::SetDetail);
        let id = (0..state.store.len())
            .filter_map(|i| state.store.get(i))
            .find(|it| it.kind == phoenix_core::MediaKind::Video && it.duration_ms.unwrap_or(0) > 0)
            .unwrap()
            .id;
        state.open_viewer(id);
        let mut rt = keyed_runtime(state);
        for digit in [5, 0, 1, 2, 3, 4] {
            rt.key(text_key(&digit.to_string()));
            rt.frame(0.0);
            assert_eq!(
                rt.state.selected_item_detail.as_ref().unwrap().rating,
                digit
            );
        }
        let before = rt.state.selected_item_detail.as_ref().unwrap().favourite;
        rt.key(text_key("l"));
        rt.frame(0.0);
        assert_ne!(
            rt.state.selected_item_detail.as_ref().unwrap().favourite,
            before
        );
        let inspector = rt.state.viewer_inspector_open;
        rt.key(text_key("i"));
        rt.frame(0.0);
        assert_ne!(rt.state.viewer_inspector_open, inspector);
        rt.state
            .bind_shortcut(ShortcutAction::ToggleInspector, KeyChord::plain("V"));
        rt.key(text_key("v"));
        rt.frame(0.0);
        assert_eq!(rt.state.viewer_inspector_open, inspector);
        rt.key(text_key("?"));
        rt.frame(0.0);
        assert_eq!(rt.state.dialog, Some(dialogs::Dialog::Shortcuts));
    }

    #[test]
    fn ux_audit_video_skip_shortcuts_and_play_button_preserve_position() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        // Find a video item in the demo set.
        let video_id = (0..state.store.len())
            .filter_map(|i| state.store.get(i))
            .find(|it| {
                it.kind == phoenix_core::MediaKind::Video && it.duration_ms.unwrap_or(0) >= 30_000
            })
            .expect("demo has a >=30s video")
            .id;
        state.open_viewer(video_id);
        let mut rt = keyed_runtime(state);

        // Alt+Right skips forward +10s twice -> 20s.
        for _ in 0..2 {
            rt.key(key_event(
                Key::Right,
                Mods {
                    alt: true,
                    ..Mods::default()
                },
            ));
        }
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("0:20")),
            "expected 0:20 after 2×Alt+Right, got {:?}",
            rt.state.status_toast
        );

        // `Shift+Left` skips back -3s (VLC very-short jump) -> 17s.
        rt.key(key_event(
            Key::Left,
            Mods {
                shift: true,
                ..Mods::default()
            },
        ));
        rt.frame(0.0);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("0:17")),
            "expected 0:17 after Shift+Left, got {:?}",
            rt.state.status_toast
        );

        // Clicking Play/Pause MUST NOT jump the seek track back to 0:00!
        click(&mut rt, "viewer-play");
        // Frame step forward with `.` stays at 0:17 (+1 frame = +33ms, proving Play did not reset to 0!).
        rt.key(key_event(Key::Text(".".into()), Mods::default()));
        rt.frame(0.0);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Step +1 frame") && t.contains("0:17")),
            "Play button must not reset video position and `.` steps a frame! got {:?}",
            rt.state.status_toast
        );

        // Clicking `+10s` transport button skips to 27s.
        click(&mut rt, "viewer-skip-fwd");
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("0:27")),
            "expected 0:27 after +10s button, got {:?}",
            rt.state.status_toast
        );
    }

    #[test]
    fn ux_audit_inspector_caption_safety_at_1_5m_items_and_no_duplicate_palette_dots() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.total_items = 1_508_099;
        let mut rt = Runtime::new(state, view, (1440.0, 900.0), Env::new(true, 1.0));
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = 138.0;
        insets.height = crate::theme::TOOLBAR_HEIGHT;
        rt.set_chrome_insets(insets);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let caption_zone = [1440.0 - 138.0, 0.0, 138.0, crate::theme::TOOLBAR_HEIGHT];
        for key in ["inspector-position", "inspector-prev", "inspector-next"] {
            let r = rect(&rt, key);
            assert!(
                !rects_overlap(r, caption_zone),
                "{key} {r:?} overlaps Windows caption zone {caption_zone:?}"
            );
        }
        assert!(
            rt.presented("palette-dots").is_none(),
            "duplicate palette-dots must never be rendered"
        );
        assert!(
            rt.presented("palette-strip").is_some(),
            "single unified palette-strip is rendered"
        );
    }

    #[test]
    fn status_toast_and_tag_chip_clear_each_other_bidirectionally() {
        let tag_id = phoenix_core::TagId(1);
        let tag_name = "tina";
        let make_filtered = || {
            let mut state = demo_state(true, ActiveView::SetDetail);
            state.filter.tags = vec![phoenix_core::TagPredicate::Has(tag_id)];
            state.status_toast_filter = Some(crate::state::ToastFilterLink::Tag(tag_id));
            state.status_toast = Some(format!("Filtering by tag “{tag_name}” · Click × to clear"));
            keyed_runtime(state)
        };

        // 1. Clicking the toast dismiss `×` clears BOTH the toast and the tag filter!
        let mut rt = make_filtered();
        assert!(rt.presented("status-toast").is_some());
        assert!(rt.presented("filter-active-tag-0").is_some());
        click(&mut rt, "status-toast-dismiss");
        assert!(rt.state.status_toast.is_none());
        assert!(rt.state.status_toast_filter.is_none());
        assert!(
            rt.state.filter.tags.is_empty(),
            "dismissing tag filter toast must also clear filter.tags"
        );

        // 2. Clicking the toast body itself clears BOTH the toast and the tag filter!
        let mut rt = make_filtered();
        click(&mut rt, "status-toast");
        assert!(rt.state.status_toast.is_none());
        assert!(rt.state.status_toast_filter.is_none());
        assert!(rt.state.filter.tags.is_empty());

        // 3. Clicking the `#tag ×` filter chip clears BOTH the filter and the linked toast!
        let mut rt = make_filtered();
        click(&mut rt, "filter-active-tag-0");
        assert!(rt.state.filter.tags.is_empty());
        assert!(
            rt.state.status_toast.is_none(),
            "removing #tag chip must also clear the linked status toast"
        );
    }

    #[test]
    fn docked_viewer_pane_toggles_independently_and_hides_redundant_inspector_preview() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.inspector_open = true;
        state.viewer_pane_open = false;
        let mut rt = keyed_runtime(state);
        assert!(rt.presented("viewer-pane").is_none());
        assert!(rt.presented("preview").is_some());

        // Press `V` to open docked Viewer sidebar beside Info inspector.
        rt.key(key_event(Key::Text("v".into()), Mods::default()));
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(rt.state.viewer_pane_open);
        assert!(rt.state.inspector_open);
        assert!(rt.presented("viewer-pane").is_some());
        assert!(rt.presented("viewer-pane-stage").is_some());
        assert!(
            rt.presented("preview").is_none(),
            "Inspector must hide redundant preview card when docked Viewer sidebar is open"
        );
        assert!(
            rt.presented("palette-strip").is_some(),
            "Inspector still keeps color palette strip"
        );

        // Press `V` again to close docked Viewer sidebar -> Inspector preview returns.
        rt.key(key_event(Key::Text("v".into()), Mods::default()));
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(!rt.state.viewer_pane_open);
        assert!(rt.presented("viewer-pane").is_none());
        assert!(rt.presented("preview").is_some());
    }

    #[test]
    fn pairing_links_use_only_origins_the_mobile_client_can_open() {
        use crate::state::{
            extract_pairing_url_param, pairing_access_code, rebuild_pairing_uri_with_url,
        };
        let base = "suzaku://pair?url=http%3A%2F%2F%5Bfd00%3A%3A2%5D%3A45123&token=a%2Bb%3D&name=Test%20PC";
        for (input, expected) in [
            ("work.local", "http://work.local:45123"),
            (" 100.75.40.7:47120/ ", "http://100.75.40.7:47120"),
            ("HTTPS://Studio.Example.ORG/", "https://studio.example.org"),
            ("https://例.example", "https://xn--fsq.example"),
            ("[fd00::2]", "http://[fd00::2]:45123"),
            ("[fd00::2]:8080", "http://[fd00::2]:8080"),
            ("http://work.local:1", "http://work.local:1"),
            ("https://work.local:65535", "https://work.local:65535"),
        ] {
            let link = rebuild_pairing_uri_with_url(base, input).expect(input);
            assert_eq!(
                extract_pairing_url_param(&link).as_deref(),
                Some(expected),
                "{input}"
            );
            assert_eq!(pairing_access_code(&link).as_deref(), Some("a+b="));
            assert!(link.ends_with("&name=Test%20PC"));
        }
    }

    #[test]
    fn pairing_rejects_invalid_ports_and_addresses_mobile_would_reinterpret() {
        use crate::state::normalize_custom_pairing_url;
        for input in [
            "work.local:70000",
            "http://work.local:bad",
            "host:0",
            "host:",
            "host:+80",
            "https://studio.example.org/media/",
            "studio.example.org/media",
            "studio.local/..",
            "studio.local?test",
            "https://host#frag",
            "https://user:pw@host",
            "http://@host",
            "foo bar",
            "https:///host",
            "//host",
            "ftp://host",
            "http://",
            ":47120",
            "bad\\host",
            "host%2fother",
            "host&other",
            "-bad.example",
            "host.",
            "fd00::2",
            "[broken]",
            "[::1]:",
            "[::1]:0",
            "127.1",
            "010.0.0.1",
        ] {
            assert_eq!(normalize_custom_pairing_url(input, 47120), None, "{input}");
        }
    }

    #[test]
    fn pairing_modal_allows_custom_tailscale_or_any_url_and_updates_uri_and_qr() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.apply_pairing_info(crate::library::DaemonPairingInfo {
            daemon_reachable: true,
            lan_enabled: true,
            pairing_uri: Some(
                "suzaku://pair?url=http%3A%2F%2F192.168.1.50%3A47120&token=secret123&name=Studio-PC"
                    .to_string(),
            ),
            urls: vec![
                "http://192.168.1.50:47120".to_string(),
                "http://100.88.12.34:47120".to_string(),
                "http://desktop.tailnet.ts.net:47120".to_string(),
            ],
            error: None,
            mcp_tool_count: None,
            paired_devices: None,
        });
        state.set_pairing_custom_url("https://suzaku.example.ts.net".to_string());
        let uri = state.effective_pairing_uri().expect("uri built");
        assert!(
            uri.contains("url=https://suzaku.example.ts.net"),
            "custom URL must be placed into pairing URI, got {uri}"
        );
        assert!(uri.contains("token=secret123"));
        assert!(uri.contains("name=Studio-PC"));

        state.pairing_modal_open = true;
        let mut rt = keyed_runtime(state);
        assert!(rt.presented("pairing-url-input").is_some());
        assert!(rt.presented("pairing-qr-image").is_some());
        assert!(rt.presented("pairing-url-chip-0").is_some());
        assert!(rt.presented("pairing-url-chip-1").is_some());
        assert!(rt.presented("pairing-url-chip-2").is_some());
        assert!(rt.presented("pairing-url-error").is_none());

        // A mid-edit invalid URL (whitespace) MUST NOT lock out pairing or overwrite saved prefs!
        rt.update(|state, _| state.set_pairing_custom_url("http://my bad host".to_string()));
        rt.frame(0.0);
        assert_eq!(
            rt.state.prefs.pairing_url_override, "https://suzaku.example.ts.net",
            "invalid custom URL must never be persisted to prefs"
        );
        assert!(rt.state.effective_pairing_uri().is_none());
        assert!(rt.presented("pairing-url-input").is_some());
        assert!(rt.presented("pairing-url-error").is_some());
        for key in [
            "pairing-qr-image",
            "pairing-copy",
            "pairing-copy-address",
            "pairing-copy-code",
        ] {
            assert!(rt.presented(key).is_none(), "invalid URL must hide {key}");
        }
        click(&mut rt, "pairing-url-chip-1");
        assert!(
            rt.state
                .effective_pairing_uri()
                .unwrap()
                .contains("100.88.12.34:47120")
        );
        assert!(rt.presented("pairing-qr-image").is_some());
        assert!(rt.presented("pairing-url-error").is_none());
    }

    #[test]
    fn pair_mobile_from_settings_overlays_settings_and_returns_to_settings_on_dismiss() {
        struct ResetTestDataDir;
        impl Drop for ResetTestDataDir {
            fn drop(&mut self) {
                crate::library::clear_test_daemon_data_dir();
            }
        }
        let _reset = ResetTestDataDir;
        // Keep `open_pairing_modal()` deterministic and offline during this UI stacking test.
        crate::library::set_test_daemon_data_dir(None);

        let mut state = demo_state(true, ActiveView::SetDetail);
        state.settings_open = true;
        state.settings_tab = crate::state::SettingsTab::McpAndSync;
        state.apply_pairing_info(crate::library::DaemonPairingInfo {
            daemon_reachable: true,
            lan_enabled: true,
            pairing_uri: Some(
                "suzaku://pair?url=http://192.168.1.50:47120&token=secret123&name=StudioDesk"
                    .to_string(),
            ),
            urls: vec!["http://192.168.1.50:47120".to_string()],
            ..Default::default()
        });

        let mut rt = keyed_runtime(state);
        rt.frame(0.5);
        rt.frame(0.5);

        let rect_of = |rt: &rune::Runtime<DesktopState>, key: &str| -> [f32; 4] {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
                .unwrap_or_else(|| panic!("{key} mounted"))
                .rect
        };

        // Scroll Settings to reveal the "Pair Mobile…" button inside Mobile Companion Pairing.
        let [sx, sy, sw, sh] = rect_of(&rt, "settings-scroll");
        for _ in 0..40 {
            let r = rect_of(&rt, "settings-open-pair");
            if r[1] >= sy && r[1] + r[3] <= sy + sh {
                break;
            }
            rt.wheel_event(rune::WheelEvent::new(0.0, -60.0).at(sx + sw * 0.5, sy + sh * 0.5));
            rt.frame(0.5);
        }

        // Open Pair Mobile from Settings: Settings MUST remain open underneath!
        click(&mut rt, "settings-open-pair");
        rt.frame(0.5);
        assert!(
            rt.state.settings_open,
            "Settings must stay open behind Pair Mobile"
        );
        assert!(rt.state.pairing_modal_open, "Pair Mobile must be open");
        assert_eq!(rt.state.settings_tab, crate::state::SettingsTab::McpAndSync);

        // Verify z-order: pairing-modal-scrim mounts after settings-scrim (painted & hit-tested on top).
        let elems = rt.elements();
        let settings_idx = elems
            .iter()
            .position(|e| e.key.as_deref() == Some("settings-scrim") && !e.exiting)
            .expect("settings-scrim mounted");
        let pairing_idx = elems
            .iter()
            .position(|e| e.key.as_deref() == Some("pairing-modal-scrim") && !e.exiting)
            .expect("pairing-modal-scrim mounted");
        assert!(
            pairing_idx > settings_idx,
            "pairing-modal-scrim ({pairing_idx}) must render above settings-scrim ({settings_idx})"
        );

        // 1. Clicking Close button dismisses ONLY Pair Mobile.
        click(&mut rt, "pairing-close");
        rt.frame(0.5);
        assert!(!rt.state.pairing_modal_open);
        assert!(
            rt.state.settings_open,
            "Closing Pair Mobile via Close button must keep Settings open"
        );
        assert_eq!(rt.state.settings_tab, crate::state::SettingsTab::McpAndSync);

        // 2. Clicking header Esc button dismisses ONLY Pair Mobile.
        click(&mut rt, "settings-open-pair");
        rt.frame(0.5);
        assert!(rt.state.pairing_modal_open && rt.state.settings_open);
        click(&mut rt, "pairing-header-close");
        rt.frame(0.5);
        assert!(!rt.state.pairing_modal_open);
        assert!(
            rt.state.settings_open,
            "Closing Pair Mobile via header close must keep Settings open"
        );

        // 3. Clicking the Pair modal's backdrop outside Pair modal (over Settings panel) dismisses ONLY Pair Mobile.
        click(&mut rt, "settings-open-pair");
        rt.frame(0.5);
        let sm = rect_of(&rt, "settings-modal");
        let pm = rect_of(&rt, "pairing-modal");
        // Aim at a spot inside Settings modal but left of Pair modal.
        let backdrop_over_settings_x = (sm[0] + pm[0]) * 0.5;
        let backdrop_over_settings_y = sm[1] + 24.0;
        assert!(backdrop_over_settings_x < pm[0]);
        rt.pointer_move(backdrop_over_settings_x, backdrop_over_settings_y);
        rt.pointer_down(backdrop_over_settings_x, backdrop_over_settings_y);
        rt.pointer_up(backdrop_over_settings_x, backdrop_over_settings_y);
        rt.frame(0.5);
        assert!(!rt.state.pairing_modal_open);
        assert!(
            rt.state.settings_open,
            "Clicking Pair modal backdrop over Settings must keep Settings open"
        );

        // 4. Clicking the outer scrim (outside both modals) also dismisses ONLY Pair Mobile.
        click(&mut rt, "settings-open-pair");
        rt.frame(0.5);
        rt.pointer_move(8.0, 8.0);
        rt.pointer_down(8.0, 8.0);
        rt.pointer_up(8.0, 8.0);
        rt.frame(0.5);
        assert!(!rt.state.pairing_modal_open);
        assert!(
            rt.state.settings_open,
            "Clicking outer scrim while Pair modal is open must dismiss only Pair modal"
        );

        // 5. Pressing Esc once closes ONLY Pair Mobile; pressing Esc a second time closes Settings.
        click(&mut rt, "settings-open-pair");
        rt.frame(0.5);
        assert!(rt.state.pairing_modal_open && rt.state.settings_open);
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.5);
        assert!(
            !rt.state.pairing_modal_open,
            "First Esc must close Pair Mobile"
        );
        assert!(
            rt.state.settings_open,
            "First Esc must keep Settings open underneath"
        );
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.5);
        assert!(!rt.state.settings_open, "Second Esc must close Settings");

        // 6. Opening Pair Mobile outside Settings still dismisses cleanly to the main workspace.
        rt.update(|s, _| s.open_pairing_modal());
        rt.frame(0.5);
        assert!(rt.state.pairing_modal_open && !rt.state.settings_open);
        assert!(
            rt.state.modal_overlay_open(),
            "Pair Mobile must report modal_overlay_open()"
        );
        // F10 must not open the app menu behind Pair Mobile.
        rt.key(key_event(Key::Function(10), Mods::default()));
        rt.frame(0.0);
        assert!(
            !rt.state.app_menu.open,
            "F10 must be blocked while Pair Mobile is open"
        );
        assert!(rt.state.pairing_modal_open);
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.5);
        assert!(!rt.state.pairing_modal_open && !rt.state.settings_open);
    }

    #[test]
    fn desktop_paired_device_revoke_ignores_in_flight_refresh_and_stale_probes() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        let dev = crate::library::PairedDeviceInfo {
            id: "dev-1".to_string(),
            name: "Studio iPhone".to_string(),
            platform: crate::library::PairedDevicePlatform::Ios,
            user_agent: None,
            remote_addr: Some("100.64.0.12".to_string()),
            paired_at_ms: 1_000,
            last_seen_ms: 2_000,
        };
        state.paired_devices = vec![dev.clone()];
        state.paired_devices_loading = true;
        let gen_before_revoke = state.paired_devices_gen;
        let server_gen_before_revoke = state.server_status_gen;

        // Simulate an in-flight revoke (with a waker-like pending state).
        state.paired_device_revoking = Some("dev-1".to_string());
        state.paired_devices_gen = state.paired_devices_gen.wrapping_add(1);
        state.server_status_gen = state.server_status_gen.wrapping_add(1);
        let gen_during_revoke = state.paired_devices_gen;

        // Even a refresh matching the current generation is ignored while revoking.
        assert!(!state.apply_paired_devices(gen_during_revoke, Ok(vec![dev.clone()])));
        assert!(!state.apply_paired_devices(gen_before_revoke, Ok(vec![dev.clone()])));
        assert_ne!(state.server_status_gen, server_gen_before_revoke);

        // Revoke finishes: bumps paired_devices_gen and clears loading so older refreshes cannot overwrite.
        state.apply_paired_device_revoked("dev-1", "Studio iPhone", Ok(Vec::new()));
        assert!(state.paired_devices.is_empty());
        assert!(!state.paired_devices_loading);
        assert!(state.paired_device_revoking.is_none());
        assert!(!state.apply_paired_devices(gen_during_revoke, Ok(vec![dev])));
        assert!(state.paired_devices.is_empty());
    }

    #[test]
    fn video_overlay_controls_show_on_hover_even_when_chrome_hidden_and_persist_prefs() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        let video_id = (0..state.store.len())
            .filter_map(|i| state.store.get(i))
            .find(|it| it.kind == phoenix_core::MediaKind::Video)
            .expect("demo has a video")
            .id;
        state.open_viewer(video_id);
        let mut rt = keyed_runtime(state);

        for key in [
            "viewer-video-stage",
            "viewer-transport",
            "viewer-play",
            "viewer-step-back",
            "viewer-step-fwd",
            "viewer-mute",
            "viewer-volume-bar",
            "viewer-speed",
            "viewer-loop",
            "viewer-video-fullscreen",
        ] {
            assert!(rt.presented(key).is_some(), "expected video control {key}");
        }

        // Toggle mute & loop and confirm they persist to DesktopPreferences.
        let was_muted = rt.state.prefs.video_muted;
        click(&mut rt, "viewer-mute");
        assert_eq!(rt.state.prefs.video_muted, !was_muted);
        let was_loop = rt.state.prefs.video_looping;
        click(&mut rt, "viewer-loop");
        assert_eq!(rt.state.prefs.video_looping, !was_loop);

        // In fullscreen/chrome-hidden mode, hovering the video still reveals overlay controls + Exit FS.
        rt.state.viewer_chrome_hidden = true;
        rt.state.viewer_video_hovering = true;
        rt.frame(0.0);
        assert!(rt.presented("viewer-transport").is_some());
        assert!(rt.presented("viewer-video-fullscreen").is_some());

        // Narrow stages (docked 380px pane video & 9:16 portrait video): transport capsule must
        // stay strictly inside `viewer-video-stage` with zero horizontal overflow!
        for scene_fn in [scene_viewer_pane_video, scene_viewer_video_portrait] {
            let mut narrow_state = DesktopState::default();
            scene_fn(&mut narrow_state);
            let narrow_rt = keyed_runtime(narrow_state);
            let stage_r = rect(&narrow_rt, "viewer-video-stage");
            let cap_r = rect(&narrow_rt, "viewer-transport-capsule");
            assert!(
                cap_r[0] >= stage_r[0] - 0.5
                    && cap_r[0] + cap_r[2] <= stage_r[0] + stage_r[2] + 0.5,
                "video transport capsule {cap_r:?} overflowed video stage {stage_r:?}"
            );
        }
    }

    #[test]
    fn individual_shortcut_reset_undoes_a_swap_and_both_keys_work() {
        use crate::state::ShortcutAction::{ToggleInspector, ToggleViewerPane};
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.open_settings(crate::state::SettingsTab::Shortcuts);
        let mut rt = keyed_runtime(state);
        click(&mut rt, "set-shortcut-4");
        rt.key(key_event(Key::Text("v".into()), Mods::default()));
        rt.frame(0.0);
        rt.frame(0.5);
        assert_eq!(
            rt.state.shortcut_for(ToggleViewerPane),
            ToggleInspector.default_chord()
        );
        click(&mut rt, "set-shortcut-reset-4");
        for action in [ToggleInspector, ToggleViewerPane] {
            assert_eq!(rt.state.shortcut_for(action), action.default_chord());
            assert!(!rt.state.prefs.shortcuts.contains_key(&action));
        }
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.5);
        assert!(!rt.state.settings_open);
        let inspector = rt.state.inspector_open;
        let pane = rt.state.viewer_pane_open;
        rt.key(key_event(Key::Text("i".into()), Mods::default()));
        rt.frame(0.0);
        assert_eq!(
            (rt.state.inspector_open, rt.state.viewer_pane_open),
            (!inspector, pane)
        );
        rt.key(key_event(Key::Text("v".into()), Mods::default()));
        rt.frame(0.0);
        assert_eq!(
            (rt.state.inspector_open, rt.state.viewer_pane_open),
            (!inspector, !pane)
        );
    }

    #[test]
    fn custom_shortcuts_capture_rebind_execute_and_reset() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.open_settings(crate::state::SettingsTab::Shortcuts);
        let mut rt = keyed_runtime(state);
        assert!(rt.presented("set-shortcut-0").is_some());
        assert!(rt.presented("set-shortcuts-reset-all").is_some());

        // Real UI click-to-capture on ToggleInspector (index 4 in ShortcutAction::ALL).
        click(&mut rt, "set-shortcut-4");
        assert_eq!(
            rt.state.capturing_shortcut,
            Some(crate::state::ShortcutAction::ToggleInspector)
        );
        rt.key(key_event(
            Key::Command('i'),
            Mods {
                ctrl: true,
                shift: true,
                ..Mods::default()
            },
        ));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.capturing_shortcut.is_none());
        let bound = rt
            .state
            .shortcut_for(crate::state::ShortcutAction::ToggleInspector);
        assert_eq!(bound.display_label(), "Ctrl+Shift+I");

        // Conflict swap: binding ToggleInspector to `V` (ToggleViewerPane's default) swaps cleanly!
        rt.state.bind_shortcut(
            crate::state::ShortcutAction::ToggleInspector,
            crate::state::KeyChord::plain("V"),
        );
        assert_eq!(
            rt.state
                .shortcut_for(crate::state::ShortcutAction::ToggleInspector)
                .display_label(),
            "V"
        );
        assert_eq!(
            rt.state
                .shortcut_for(crate::state::ShortcutAction::ToggleViewerPane)
                .display_label(),
            "Ctrl+Shift+I"
        );

        // Fixed reserved key (e.g. `0`) is refused cleanly without breaking existing bindings.
        rt.state.bind_shortcut(
            crate::state::ShortcutAction::ToggleInspector,
            crate::state::KeyChord::plain("0"),
        );
        assert_eq!(
            rt.state
                .shortcut_for(crate::state::ShortcutAction::ToggleInspector)
                .display_label(),
            "V"
        );

        // Bind back to Ctrl+Shift+I and verify execution with Settings closed.
        rt.state.bind_shortcut(
            crate::state::ShortcutAction::ToggleInspector,
            crate::state::KeyChord {
                key: "I".to_string(),
                ctrl: true,
                shift: true,
                alt: false,
            },
        );
        rt.state.close_settings();
        rt.frame(1.0 / 60.0);
        let was_open = rt.state.inspector_open;
        rt.key(key_event(Key::Text("i".into()), Mods::default()));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.inspector_open, was_open, "old key I must not fire");
        rt.key(key_event(
            Key::Command('i'),
            Mods {
                ctrl: true,
                shift: true,
                ..Mods::default()
            },
        ));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.inspector_open, !was_open,
            "new key Ctrl+Shift+I must fire"
        );

        // Reset restores default `I`.
        rt.state.reset_all_shortcuts();
        assert_eq!(
            rt.state
                .shortcut_for(crate::state::ShortcutAction::ToggleInspector)
                .display_label(),
            "I"
        );
    }

    #[test]
    fn theme_presets_and_custom_hex_overrides_apply_live() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        let default_theme = crate::theme::PhoenixTheme::from_state(&state);
        state.prefs.theme_preset = crate::state::ThemePreset::WarmDarkroom;
        let warm_theme = crate::theme::PhoenixTheme::from_state(&state);
        assert_ne!(default_theme.bg.r, warm_theme.bg.r);

        state.prefs.accent_hex = "#FF5500".to_string();
        state.prefs.custom_bg_hex = "#111214".to_string();
        state.prefs.custom_surface_hex = "#1A1C22".to_string();
        let custom = crate::theme::PhoenixTheme::from_state(&state);
        assert_eq!(custom.accent, crate::theme::rgba(0xFF, 0x55, 0x00, 1.0));
        assert_eq!(custom.bg, crate::theme::rgba(0x11, 0x12, 0x14, 1.0));
        assert_eq!(custom.surface, crate::theme::rgba(0x1A, 0x1C, 0x22, 1.0));

        state.open_settings(crate::state::SettingsTab::Appearance);
        let rt = keyed_runtime(state);
        assert!(rt.presented("set-accent-hex").is_some());
        assert!(rt.presented("set-bg-hex").is_some());
        assert!(rt.presented("set-surface-hex").is_some());
        assert!(rt.presented("set-theme-reset").is_some());
    }

    // ── Ctrl+F, `?` over the Viewer, Ctrl+V import, studio dock ─────────────────

    #[test]
    fn ctrl_f_focuses_the_toolbar_search_and_ctrl_k_stays_the_palette() {
        let mut rt = keyed_runtime(demo_state(true, ActiveView::SetDetail));
        press(&mut rt, Key::Command('f'), false);
        assert!(rt.state.search_focused, "Ctrl+F focuses search");
        assert!(rt.state.search_autocomplete_open);
        assert!(
            !rt.state.command_palette_open,
            "Ctrl+F no longer opens the palette"
        );
        assert!(
            rt.state.filter_bar_open,
            "Ctrl+Shift+F is still the filter bar"
        );
        // Ctrl+K: still the palette.
        let mut rt = keyed_runtime(demo_state(true, ActiveView::SetDetail));
        press(&mut rt, Key::Command('k'), false);
        assert!(rt.state.command_palette_open);
    }

    #[test]
    fn question_mark_opens_the_shortcut_sheet_over_the_viewer() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_open = true;
        let mut rt = keyed_runtime(state);
        rt.key(text_key("?"));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.dialog, Some(dialogs::Dialog::Shortcuts));
        assert!(
            rt.presented("dialog-panel").is_some(),
            "the sheet is mounted over the Viewer, not just flagged"
        );
        rt.key(key_event(Key::Escape, Mods::default()));
        rt.frame(0.0);
        assert!(rt.state.dialog.is_none());
    }

    #[test]
    fn ctrl_v_reads_the_clipboard_and_imports_or_explains() {
        let board = rune::clipboard::memory();
        let mut rt = keyed_runtime(demo_state(true, ActiveView::SetDetail));
        rt.use_clipboard(&board);
        board.set_text("nothing importable here");
        press(&mut rt, Key::Command('v'), false);
        rt.frame(2.0 / 60.0);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("no files, image or http(s) URLs")),
            "toast: {:?}",
            rt.state.status_toast
        );
    }

    #[test]
    fn dock_edges_auto_stack_at_the_same_width_and_preserve_saved_order() {
        use DockPanel::*;
        for edge in [DockEdge::Left, DockEdge::Right] {
            let mut state = DesktopState {
                sidebar_collapsed: true,
                viewer_pane_open: true,
                viewer_pane_width: 340.0,
                inspector_open: true,
                inspector_width: 280.0,
                assistant_open: true,
                assistant_width: 280.0,
                ..DesktopState::default()
            };
            let docks = &mut state.prefs.panel_docks;
            docks.move_to_edge(Viewer, edge);
            docks.move_to_edge(Info, edge);
            docks.stack_with(Assistant, Info, true);
            let fit = 368.0 + 340.0 + 280.0 + 4.0 * theme::DOCK_INSET + 2.0 * theme::HANDLE_WIDTH;
            let wide = DockLayout::new(&state, fit, 800.0);
            let narrow = DockLayout::new(&state, fit - 1.0, 800.0);
            assert_eq!(wide.span.1, 368.0);
            assert!(narrow.span.1 >= 368.0);
            let (before, after, expected) = match edge {
                DockEdge::Left => (
                    &wide.left_cols,
                    &narrow.left_cols,
                    [Viewer, Assistant, Info],
                ),
                DockEdge::Right => (
                    &wide.right_cols,
                    &narrow.right_cols,
                    [Assistant, Info, Viewer],
                ),
                DockEdge::Bottom => unreachable!(),
            };
            assert_eq!(before.len(), 2);
            assert!(before.iter().all(|column| !column.auto_stacked));
            assert_eq!(after.len(), 1);
            assert!(after[0].auto_stacked);
            assert_eq!(after[0].panels, expected);
        }
    }

    #[test]
    fn dock_badges_clear_captions_and_disappear_on_resize_or_manual_stacking() {
        use DockPanel::*;
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_pane_open = true;
        state.assistant_open = true;
        state.prefs.panel_docks.move_to_edge(Viewer, DockEdge::Left);
        let saved = state.prefs.panel_docks;
        let mut rt = Runtime::new(state, view, MIN_WINDOW_SIZE, Env::new(true, 1.0));
        let mut insets = rune::ChromeInsets::default();
        insets.leading = 80.0;
        insets.trailing = 138.0;
        insets.height = 42.0;
        rt.set_chrome_insets(insets);
        rt.frame(0.0);
        rt.frame(0.5);
        let left = "sidebar-dock-button-auto-stack-badge";
        let right = "assistant-dock-button-auto-stack-badge";
        assert!(rect(&rt, "main-panel")[2] >= 368.0);
        for (badge, button) in [
            (left, "sidebar-dock-button"),
            (right, "assistant-dock-button"),
        ] {
            let r = rect(&rt, badge);
            inside(rect(&rt, button), r, badge);
            assert!(
                r[1] >= insets.height
                    || (r[0] >= insets.leading
                        && r[0] + r[2] <= MIN_WINDOW_SIZE.0 - insets.trailing)
            );
        }

        rt.set_viewport((1920.0, 1000.0), 1.0);
        rt.frame(0.0);
        rt.frame(0.5);
        assert_eq!(rt.state.prefs.panel_docks, saved);
        assert!(!live(&rt, left) && !live(&rt, right));
        assert!(live(&rt, "viewer-pane-dock") && live(&rt, "inspector-dock"));

        rt.state
            .prefs
            .panel_docks
            .stack_with(Viewer, Library, false);
        rt.state.prefs.panel_docks.stack_with(Assistant, Info, true);
        rt.set_viewport(MIN_WINDOW_SIZE, 1.0);
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(live(&rt, "left-stack") && live(&rt, "studio-stack"));
        assert!(!live(&rt, left) && !live(&rt, right));
    }

    #[test]
    fn info_and_assistant_dock_side_by_side_and_panels_move_and_stack() {
        // 1. Opening Assistant docks beside Info by default (never replaces it), and all 3 studio
        //    panels (Viewer + Info + Assistant) can stay open together on a wide window.
        let mut state = DesktopState {
            inspector_open: true,
            assistant_open: true,
            viewer_pane_open: true,
            ..demo_state(true, ActiveView::SetDetail)
        };
        let mut rt = Runtime::new(state.clone(), view, (1920.0, 1000.0), Env::new(true, 2.0));
        rt.frame(0.0);
        assert!(live(&rt, "viewer-pane-dock"));
        assert!(live(&rt, "inspector-dock"));
        assert!(live(&rt, "assistant-dock"));
        assert!(live(&rt, "sidebar-dock-button"));
        assert!(live(&rt, "viewer-pane-dock-button"));
        assert!(live(&rt, "inspector-dock-button"));
        assert!(live(&rt, "assistant-dock-button"));
        assert_finite_layout(&rt, "three-right-panels");

        // 2. Dock Assistant at the Bottom: renders below main-dock inside bottom-dock.
        panel_dock::apply_dock_menu_pick(&mut rt.state, DockPanel::Assistant, "edge-bottom");
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(live(&rt, "bottom-dock"));
        assert!(live(&rt, "bottom-dock-resize-handle"));
        let main_r = rect(&rt, "main-dock");
        let bot_r = rect(&rt, "bottom-dock");
        assert!(
            bot_r[1] >= main_r[1] + main_r[3] - 1.0,
            "bottom dock sits below main-dock: main={main_r:?} bottom={bot_r:?}"
        );
        assert_finite_layout(&rt, "assistant-bottom-dock");

        // 3. Stack Viewer above Assistant on the Right while Info stays in its own column.
        let mut stacked_state = state.clone();
        panel_dock::apply_dock_menu_pick(
            &mut stacked_state,
            DockPanel::Viewer,
            "stack-above-assistant",
        );
        let mut rt_stack = Runtime::new(stacked_state, view, (1920.0, 1000.0), Env::new(true, 2.0));
        rt_stack.frame(0.0);
        rt_stack.frame(0.5);
        assert!(live(&rt_stack, "inspector-dock"));
        let viewer_r = rect(&rt_stack, "viewer-pane");
        let ai_r = rect(&rt_stack, "assistant");
        assert!(
            viewer_r[1] + viewer_r[3] <= ai_r[1] + 2.0,
            "Viewer stacked above Assistant: viewer={viewer_r:?} ai={ai_r:?}"
        );
        assert_finite_layout(&rt_stack, "viewer-stacked-above-ai");

        // 4. Move Library Browser from Left to Right.
        state
            .prefs
            .panel_docks
            .move_to_edge(DockPanel::Library, DockEdge::Right);
        let mut rt2 = runtime(state);
        rt2.frame(0.0);
        let main_r = rect(&rt2, "main-dock");
        let sb_r = rect(&rt2, "sidebar");
        assert!(
            sb_r[0] >= main_r[0] + main_r[2] - 2.0,
            "Library browser docked on the Right: main={main_r:?} sidebar={sb_r:?}"
        );
        assert_finite_layout(&rt2, "library-on-right");
    }

    #[test]
    fn every_new_text_field_key_is_registered() {
        for key in [
            "folder-description-input",
            "settings-filter-input",
            "header-search-input",
        ] {
            assert!(is_text_field_key(key), "{key}");
        }
    }

    #[test]
    fn up_and_down_switch_settings_tabs_through_on_key() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.open_settings(crate::state::SettingsTab::General);
        let mut rt = keyed_runtime(state);
        rt.key(key_event(Key::Down, Mods::default()));
        rt.frame(0.0);
        assert_eq!(rt.state.settings_tab, crate::state::SettingsTab::Appearance);
        rt.key(key_event(Key::Up, Mods::default()));
        rt.frame(0.0);
        assert_eq!(rt.state.settings_tab, crate::state::SettingsTab::General);
    }

    fn clipboard_png(shade: u8) -> rune::clipboard::ClipboardImage {
        let pixels: Vec<u8> = [shade, 90, 30, 255].repeat(5 * 3);
        rune::clipboard::ClipboardImage::from_rgba(5, 3, &pixels).expect("image")
    }

    #[test]
    fn ctrl_v_imports_a_copied_image_into_the_library() {
        let (s, dir) = live_shell("paste-image-key");
        let before = s.total_items;
        let board = rune::clipboard::memory();
        let mut rt = keyed_runtime(s);
        rt.use_clipboard(&board);
        board.set_content(rune::ClipboardContent::default().with_image(clipboard_png(9)));
        press(&mut rt, Key::Command('v'), false);
        rt.frame(2.0 / 60.0);
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Imported 1 file"),
            "toast: {:?}",
            rt.state.status_toast
        );
        assert_eq!(rt.state.total_items, before + 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_from_clipboard_in_the_file_menu_imports_a_copied_image() {
        let (s, dir) = live_shell("paste-image-menu");
        let before = s.total_items;
        let board = rune::clipboard::memory();
        let mut rt = keyed_runtime(s);
        rt.use_clipboard(&board);
        board.set_content(rune::ClipboardContent::default().with_image(clipboard_png(170)));
        crate::app_menu::open_menu_from_keyboard(&mut rt.state);
        // Down moves to File, Right opens it on "Import Files…"; the Downs after that depend on
        // where "Import from Clipboard" sits among the rows the cursor can stop on.
        rt.key(key_event(Key::Down, Mods::default()));
        rt.frame(0.0);
        assert_eq!(
            rt.state.app_menu.section,
            Some(crate::app_menu::MenuSection::File)
        );
        let downs = crate::app_menu::section_entries(&rt.state, crate::app_menu::MenuSection::File)
            .iter()
            .filter(|entry| matches!(entry, crate::app_menu::MenuEntry::Item { .. }))
            .position(|entry| {
                matches!(
                    entry,
                    crate::app_menu::MenuEntry::Item {
                        action: crate::app_menu::MenuAction::PasteImport,
                        ..
                    }
                )
            })
            .expect("the File menu offers Import from Clipboard");
        for key in std::iter::once(Key::Right)
            .chain(std::iter::repeat_n(Key::Down, downs))
            .chain([Key::Enter])
        {
            rt.key(key_event(key, Mods::default()));
            rt.frame(0.0);
        }
        rt.frame(2.0 / 60.0);
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Imported 1 file"),
            "toast: {:?}",
            rt.state.status_toast
        );
        assert_eq!(rt.state.total_items, before + 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ctrl_v_imports_a_pasted_file_path_into_the_library() {
        let (s, dir) = live_shell("paste-import");
        let before = s.total_items;
        let src = dir.join("pasted-photo.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 30, 30, 255]))
            .save(&src)
            .expect("png");
        let board = rune::clipboard::memory();
        let mut rt = keyed_runtime(s);
        rt.use_clipboard(&board);
        board.set_text(&src.display().to_string());
        press(&mut rt, Key::Command('v'), false);
        rt.frame(2.0 / 60.0);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.starts_with("Imported 1 file")),
            "toast: {:?}",
            rt.state.status_toast
        );
        assert!(rt.state.total_items > before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pasted_url_downloads_keep_the_url_they_came_from() {
        let (mut s, dir) = live_shell("paste-url-source");
        let lib = Arc::clone(s.live_library.as_ref().expect("library"));
        let png = |name: &str, color: u8| {
            let path = dir.join(name);
            image::RgbaImage::from_pixel(5, 5, image::Rgba([color, 40, 90, 255]))
                .save(&path)
                .expect("png");
            path
        };
        let fresh = png("000-photo.png", 10);
        let again = png("001-photo.png", 10);
        s.aux_inbox
            .lock()
            .unwrap()
            .push(crate::state::AuxDelivery::PastedDownloads {
                downloads: vec![
                    (fresh, "https://example.com/gallery/photo.png".to_string()),
                    // Same content: the existing item is not given this URL.
                    (again, "https://mirror.example/photo.png".to_string()),
                ],
                failed: 0,
            });
        assert!(s.drain_aux());
        let imported = s
            .status_toast
            .as_deref()
            .is_some_and(|t| t.starts_with("Imported 1 file"));
        assert!(imported, "toast: {:?}", s.status_toast);
        let conn = rusqlite::Connection::open(&lib.db_path).expect("open library db");
        let urls: Vec<(String, Option<String>)> = conn
            .prepare("SELECT name, url FROM items WHERE name IN ('000-photo', '001-photo')")
            .expect("prepare")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(
            urls,
            [(
                "000-photo".to_string(),
                Some("https://example.com/gallery/photo.png".to_string())
            )]
        );
        assert!(s.pasted_sources.is_empty(), "{:?}", s.pasted_sources);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_import_forgets_its_pasted_urls() {
        let (mut s, dir) = live_shell("paste-url-refused");
        let path = dir.join("000-busy.png");
        image::RgbaImage::from_pixel(3, 3, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .expect("png");
        // Another import or export holds the library and nothing queues behind it.
        s.task_busy = true;
        s.aux_inbox
            .lock()
            .unwrap()
            .push(crate::state::AuxDelivery::PastedDownloads {
                downloads: vec![(path, "https://example.com/busy.png".to_string())],
                failed: 0,
            });
        assert!(s.drain_aux());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("An import or export is still running")
        );
        assert!(s.pasted_sources.is_empty(), "{:?}", s.pasted_sources);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pasted_url_downloads_land_through_the_aux_inbox() {
        let mut s = DesktopState::default();
        s.aux_inbox
            .lock()
            .unwrap()
            .push(crate::state::AuxDelivery::PastedDownloads {
                downloads: Vec::new(),
                failed: 2,
            });
        assert!(s.drain_aux());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Could not download 2 pasted URL(s)")
        );
    }

    #[test]
    fn a_restored_folder_sort_applies_on_a_fresh_start() {
        let mut prefs = crate::state::DesktopPreferences::default();
        prefs.folder_sort_overrides.insert(
            DEMO_SET,
            crate::state::SortOrder {
                key: phoenix_core::SortKey::Rating,
                dir: phoenix_core::SortDir::Desc,
            },
        );
        let mut s = demo_state(true, ActiveView::AllItems);
        s.apply_loaded_prefs(prefs);
        s.open_folder_generic(DEMO_SET);
        assert_eq!(s.sort_key, phoenix_core::SortKey::Rating);
        s.open_library_root();
        assert_eq!(s.sort_key, phoenix_core::SortKey::CreatedAt);
    }

    // ── Track 3: overlap, toast placement, auto-dismiss, read-only, library switching ──────

    #[test]
    fn tile_badges_never_raise_over_the_filter_popover() {
        let mut rt = runtime(demo_state(true, ActiveView::AllItems));
        rt.frame(0.0);
        click(&mut rt, "filter-chip-rated");
        assert!(rt.state.filter_popover_open);
        // No tile overlay (duration pill, rings, chips, badges) is lifted into the window
        // overlay layer, where it would paint over popovers.
        for e in rt.elements() {
            if let Some(key) = e.key.as_deref()
                && (key.starts_with("item-") || key.starts_with("set-"))
            {
                assert!(!e.raised, "{key} is raised into the overlay layer");
            }
        }
        // The popover's rating chips get the pointer even where a video tile sits below them.
        click(&mut rt, "filter-rating-2");
        assert_eq!(rt.state.filter.min_rating, Some(2));
    }

    #[test]
    fn status_toast_centers_over_the_library_view_not_the_window() {
        for (sidebar, inspector, viewer_pane) in [
            (true, false, false),
            (true, true, false),
            (true, true, true),
            (false, true, false),
        ] {
            let mut state = demo_state(true, ActiveView::AllItems);
            state.sidebar_collapsed = !sidebar;
            state.inspector_open = inspector;
            state.viewer_pane_open = viewer_pane;
            state.status_toast = Some("Copied 3 items".to_string());
            let mut rt = runtime(state);
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
            let panel = rect(&rt, "main-panel");
            let toast = rect(&rt, "status-toast");
            let panel_mid = panel[0] + panel[2] / 2.0;
            let toast_mid = toast[0] + toast[2] / 2.0;
            assert!(
                (panel_mid - toast_mid).abs() < 2.5,
                "sidebar={sidebar} inspector={inspector} viewer={viewer_pane}: toast mid {toast_mid} vs panel mid {panel_mid}"
            );
            assert!(toast[0] >= panel[0] && toast[0] + toast[2] <= panel[0] + panel[2]);
        }
    }

    #[test]
    fn transient_toasts_auto_dismiss_but_filter_toasts_stay() {
        let mut s = DesktopState {
            status_toast: Some("Renamed to x".to_string()),
            ..DesktopState::default()
        };
        assert!(s.has_pending_auto_dismiss());
        s.tick_status_toast(100.0);
        assert!(s.status_toast.is_some(), "first sighting starts the clock");
        s.tick_status_toast(101.9);
        assert!(s.status_toast.is_some());
        assert!(s.tick_status_toast(102.1));
        assert!(
            s.status_toast.is_none(),
            "an ordinary confirmation is gone after ~2 s"
        );
        assert!(!s.has_pending_auto_dismiss());

        s.status_toast = Some("Tag filter: kyoto".to_string());
        s.status_toast_filter = Some(crate::state::ToastFilterLink::Tag(phoenix_core::TagId(3)));
        s.tick_status_toast(200.0);
        s.tick_status_toast(500.0);
        assert!(s.status_toast.is_some(), "filter-linked toasts persist");
    }

    #[test]
    fn toast_duration_follows_importance_in_one_place() {
        use crate::state::{TOAST_NORMAL_S, TOAST_TRIVIAL_S, TOAST_UNDO_S, toast_duration_s};
        assert_eq!(toast_duration_s("Loupe off", false), TOAST_TRIVIAL_S);
        assert_eq!(
            toast_duration_s("Loupe on (2.0× — scroll to adjust magnification)", false),
            TOAST_TRIVIAL_S
        );
        assert_eq!(toast_duration_s("Slideshow paused", false), TOAST_TRIVIAL_S);
        assert_eq!(
            toast_duration_s("+10s · 0:20 / 2:00", false),
            TOAST_TRIVIAL_S
        );
        assert_eq!(toast_duration_s("Copied", false), TOAST_NORMAL_S);
        assert!(
            toast_duration_s("Loupe works on photos — not available for this item", false)
                >= TOAST_NORMAL_S
        );
        assert!(toast_duration_s(&"x".repeat(200), false) > TOAST_NORMAL_S);
        assert_eq!(toast_duration_s("Moved to Trash", true), TOAST_UNDO_S);
        assert_eq!(
            toast_duration_s("Loupe off", true),
            TOAST_UNDO_S,
            "Undo wins"
        );
    }

    #[test]
    fn only_a_toast_that_follows_a_recorded_edit_keeps_undo_time() {
        let mut s = DesktopState::default();
        s.undo.record(crate::undo::UndoEntry::new(
            "Favorite",
            crate::undo::Edit::Many(Vec::new()),
            crate::undo::Edit::Many(Vec::new()),
        ));
        s.tick_status_toast(10.0);
        // A later, unrelated toast (loupe) does not inherit the old Undo entry.
        s.status_toast = Some("Loupe off".to_string());
        assert!(!s.status_toast_offers_undo());
        s.tick_status_toast(11.0);
        assert!(s.tick_status_toast(12.1));
        assert!(
            s.status_toast.is_none(),
            "loupe echo gone in ~1 s despite Undo history"
        );
        // An edit and its toast in the same poll window: Undo is offered and stays.
        s.undo.record(crate::undo::UndoEntry::new(
            "Favorite",
            crate::undo::Edit::Many(Vec::new()),
            crate::undo::Edit::Many(Vec::new()),
        ));
        s.status_toast = Some("Added to favorites".to_string());
        assert!(s.status_toast_offers_undo());
        s.tick_status_toast(20.0);
        assert!(!s.tick_status_toast(25.0));
        assert!(s.status_toast.is_some(), "an Undo toast lingers");
        assert!(s.tick_status_toast(26.1));
    }

    #[test]
    fn poll_ticks_toasts_away_and_keeps_waking_while_one_is_pending() {
        let mut state = demo_state(true, ActiveView::AllItems);
        state.status_toast = Some("Copied".to_string());
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(live(&rt, "status-toast"));
        // The headless runtime has no poll loop: drive the app's poll hook directly.
        let mut tx = rune::Tx::default();
        let _ = on_poll(&mut rt.state, 10.0, &mut tx);
        assert!(rt.state.status_toast.is_some());
        let _ = on_poll(&mut rt.state, 14.5, &mut tx);
        assert!(rt.state.status_toast.is_none());
        rt.frame(1.0 / 60.0);
        rt.frame(0.5);
        assert!(!live(&rt, "status-toast"));
    }

    #[test]
    fn read_only_mode_blocks_keyboard_edits_and_drops_with_a_toast() {
        let (mut s, dir) = live_shell("read-only-keys");
        s.prefs.read_only_mode = true;
        s.select_all_items();
        assert!(global_shortcut(
            &mut s,
            &key_event(Key::Delete, Mods::default())
        ));
        assert!(s.live_library.as_ref().unwrap().trashed_ids().is_empty());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Read-only mode is on")
        );
        s.status_toast = None;
        s.apply_items_rating(&[ItemId(1)], 5);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Read-only mode is on")
        );
        assert_eq!(s.undo.undo_len(), 0, "nothing recorded");
        // Unlocking makes edits work again.
        s.toggle_read_only_mode();
        assert!(!s.is_read_only());
        s.apply_items_rating(&[ItemId(1)], 5);
        assert_eq!(s.undo.undo_len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn switching_libraries_swaps_the_catalog_and_resets_id_keyed_state() {
        let (mut s, dir_a) = live_shell("switch-a");
        let (lib_b, dir_b) = crate::library::tests::seeded_library("switch-b");
        lib_b
            .create_folder("Only In B", None)
            .expect("folder unique to library B");
        let db_b = lib_b.db_path.clone();
        drop(lib_b);
        assert!(!s.folders.iter().any(|f| f.name == "Only In B"));
        let rev_before = s.folder_tree_revision;
        s.select_all_items();
        s.sidebar_width = 300.0;
        s.prefs.read_only_mode = true;
        assert!(!s.multi_selection.is_empty());
        s.switch_to_library_and_wait(db_b.clone()).expect("switch");
        assert_eq!(s.active_library_path().as_deref(), Some(db_b.as_path()));
        assert!(
            s.folders.iter().any(|f| f.name == "Only In B"),
            "library B's own folders are loaded"
        );
        assert!(
            s.folder_tree_revision > rev_before,
            "cached sidebar rows are invalidated"
        );
        assert!(
            s.multi_selection.is_empty(),
            "selection belongs to the old library"
        );
        assert_eq!(s.undo.undo_len(), 0);
        assert_eq!(s.sidebar_width, 300.0, "pane layout carries across");
        assert!(s.is_read_only(), "Read-Only Mode carries across");
        assert_ne!(s.library_name, "Phoenix");
        assert_eq!(
            s.prefs.recent_libraries.first().map(String::as_str),
            db_b.to_str()
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Switched to ")
        );
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_switcher_opens_lists_recents_and_switches() {
        let (state, dir_a) = live_shell("switcher-a");
        let (lib_b, dir_b) = crate::library::tests::seeded_library("switcher-b");
        let db_b = lib_b.db_path.clone();
        drop(lib_b);
        let mut state = state;
        state.prefs.recent_libraries = vec![db_b.to_string_lossy().to_string()];
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "sidebar-library-switcher");
        assert!(rt.state.library_switcher_open);
        assert!(live(&rt, "library-switcher-popover"));
        assert!(live(&rt, "library-switcher-active"));
        assert!(live(&rt, "library-switcher-open"));
        assert!(live(&rt, "library-switcher-adopt"));
        assert!(live(&rt, "library-switcher-readonly-switch"));
        click(&mut rt, "library-switcher-readonly-switch");
        assert!(rt.state.is_read_only());
        click(&mut rt, "library-switcher-recent-0");
        assert!(!rt.state.library_switcher_open);
        // The switch runs on the worker; the library is installed when it lands.
        assert!(
            rt.state.library_open_job.is_some(),
            "opened off the UI thread"
        );
        drain_until_installed(&mut rt.state);
        assert_eq!(
            rt.state.active_library_path().as_deref(),
            Some(db_b.as_path())
        );
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// S5: the failed-open card offers a way out besides Retry, and a recent library opens
    /// through the worker.
    #[test]
    fn the_failed_open_card_offers_other_libraries() {
        let (lib_b, dir_b) = crate::library::tests::seeded_library("failed-card-b");
        let db_b = lib_b.db_path.clone();
        drop(lib_b);
        let mut state = DesktopState::preparing_library(PathBuf::from("/nowhere/suzaku.db"));
        state.library_preparing.as_mut().unwrap().error = Some("Could not open it".into());
        state.waker = Some(Arc::new(|| {}));
        state.prefs.recent_libraries = vec![
            "/nowhere/suzaku.db".to_string(),
            db_b.to_string_lossy().to_string(),
        ];
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(live(&rt, "library-preparing-retry"));
        assert!(live(&rt, "library-preparing-open"));
        assert!(live(&rt, "library-preparing-adopt"));
        assert!(live(&rt, "library-preparing-recent-0"));
        assert!(
            !live(&rt, "library-preparing-recent-1"),
            "the failed library is not offered again"
        );
        click(&mut rt, "library-preparing-recent-0");
        assert!(rt.state.library_open_job.is_some(), "the worker opens it");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while rt.state.live_library.is_none() {
            assert!(std::time::Instant::now() < deadline);
            rt.state.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            rt.state.active_library_path().as_deref(),
            Some(db_b.as_path())
        );
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn files_dropped_on_the_preparing_card_are_queued_not_lost() {
        let state = DesktopState::preparing_library(PathBuf::from("/nowhere/suzaku.db"));
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.drop_files(
            vec![PathBuf::from("/tmp/a.png"), PathBuf::from("/tmp/b.png")],
            Some((700.0, 400.0)),
        );
        rt.frame(0.0);
        let queued = &rt.state.library_preparing.as_ref().unwrap().queued_imports;
        assert_eq!(queued.len(), 2);
    }

    fn card_texts(rt: &Runtime<DesktopState>) -> Vec<String> {
        rt.elements().into_iter().filter_map(|e| e.text).collect()
    }

    fn drain_until_installed(state: &mut DesktopState) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while state.library_preparing.is_some()
            && state
                .library_preparing
                .as_ref()
                .is_some_and(|p| p.error.is_none())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the open never finished"
            );
            state.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
    }

    /// Item 2: a library asked for while another opens used to toast "already opening", which
    /// the card never rendered, was cleared by the install, and replaced the launch notice.
    #[test]
    fn a_library_asked_for_during_an_open_shows_on_the_card_and_opens_next() {
        let (lib_a, dir_a) = crate::library::tests::seeded_library("queued-a");
        let (lib_b, dir_b) = crate::library::tests::seeded_library("queued-b");
        let (a, b) = (lib_a.db_path.clone(), lib_b.db_path.clone());
        drop((lib_a, lib_b));
        let mut state = DesktopState::preparing_library(a.clone());
        state.waker = Some(Arc::new(|| {}));
        state.show_launch_notice("launch notice".to_string());
        state.begin_library_open();
        assert!(state.library_open_job.is_some());
        state.open_library_path(b.clone());
        assert_eq!(
            state.status_toast.as_deref(),
            Some("launch notice"),
            "the launch notice is not clobbered"
        );
        assert_eq!(
            state.library_preparing.as_ref().unwrap().path,
            a,
            "the open is not interrupted"
        );
        assert_eq!(
            state.library_preparing.as_ref().unwrap().next_path.as_ref(),
            Some(&b)
        );
        // The card says so (the field alone proves nothing: nobody can see it).
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(live(&rt, "library-preparing-next"));
        assert!(
            card_texts(&rt)
                .iter()
                .any(|t| t.starts_with("Then opening ")),
            "{:?}",
            card_texts(&rt)
        );
        drain_until_installed(&mut rt.state);
        assert_eq!(
            rt.state.active_library_path().as_deref(),
            Some(b.as_path()),
            "the asked-for library"
        );
        assert_eq!(rt.state.status_toast.as_deref(), Some("launch notice"));
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            !live(&rt, "library-preparing-card"),
            "the card is gone once installed"
        );
        assert!(!live(&rt, "library-preparing-next"));
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// A library switch shows the loading card while the open runs on the worker; the library
    /// that is open stays untouched (and its shortcuts dead) until the new one is installed.
    #[test]
    fn a_library_switch_shows_the_preparing_card_and_installs_from_the_worker() {
        let (mut s, dir_a) = live_shell("switch-card-a");
        let (lib_b, dir_b) = crate::library::tests::seeded_library("switch-card-b");
        lib_b.create_folder("Only In B", None).unwrap();
        let db_b = lib_b.db_path.clone();
        lib_b.exec_sql_for_test("PRAGMA user_version = 5;");
        drop(lib_b);
        let a = s.active_library_path().unwrap();
        // The worker wakes the window at STAGE_UPGRADING, before opening the
        // database. Hold that wake until we've checked the old schema, even
        // when the worker gets scheduled before the test thread resumes.
        let ui = std::thread::current().id();
        let (wake, migration_gate) = std::sync::mpsc::sync_channel(0);
        s.waker = Some(Arc::new(move || {
            if std::thread::current().id() != ui {
                let _ = wake.send(());
            }
        }));
        s.prefs.read_only_mode = true;
        s.sidebar_width = 311.0;
        let epoch = s.actions.library_epoch;
        s.begin_library_switch(db_b.clone());
        assert!(s.library_open_job.is_some(), "the open runs on the worker");
        assert_eq!(
            s.active_library_path().as_deref(),
            Some(a.as_path()),
            "still the old library"
        );
        assert_eq!(
            rusqlite::Connection::open(&db_b)
                .unwrap()
                .query_row("PRAGMA user_version;", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            5,
            "no migration on the UI thread"
        );
        drop(migration_gate);
        let mut rt = runtime(s);
        rt.frame(0.0);
        assert!(live(&rt, "library-preparing-card"));
        assert!(live(&rt, "library-preparing-spinner"));
        assert!(!live(&rt, "library-preparing-retry"), "not failed");
        assert!(card_texts(&rt).iter().any(|t| t == "Preparing library…"));
        // No shortcut reaches the library behind the card.
        let mut tx = rune::Tx::default();
        assert!(!on_key(
            &mut rt.state,
            &key_event(Key::Function(10), Mods::default()),
            &mut tx
        ));
        assert!(!rt.state.app_menu.open);
        // Commands are refused too.
        assert!(rt.state.library_is_opening());
        drain_until_installed(&mut rt.state);
        let s = &rt.state;
        assert!(s.library_preparing.is_none());
        assert_eq!(s.active_library_path().as_deref(), Some(db_b.as_path()));
        assert!(s.folders.iter().any(|f| f.name == "Only In B"));
        assert!(s.is_read_only(), "Read-Only Mode carries across");
        assert_eq!(s.sidebar_width, 311.0, "pane layout carries across");
        assert_eq!(s.actions.library_epoch, epoch + 1, "Actions epoch moves on");
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.starts_with("Switched to "))
        );
        assert_eq!(
            s.prefs.recent_libraries.first().map(String::as_str),
            db_b.to_str()
        );
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// A failed switch ends on the error card (Retry / Open / recents / back) with the old
    /// library untouched behind it.
    #[test]
    fn a_failed_switch_offers_retry_and_a_way_back_to_the_open_library() {
        let (mut s, dir_a) = live_shell("switch-fail-a");
        let a = s.active_library_path().unwrap();
        s.waker = Some(Arc::new(|| {}));
        let bad = dir_a.join("not-a-db.db");
        std::fs::write(&bad, b"this is not a database at all, just text").unwrap();
        s.begin_library_switch(bad.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while s
            .library_preparing
            .as_ref()
            .is_some_and(|p| p.error.is_none())
        {
            assert!(std::time::Instant::now() < deadline);
            s.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        assert_eq!(
            s.active_library_path().as_deref(),
            Some(a.as_path()),
            "the old library is kept"
        );
        let mut rt = runtime(s);
        rt.frame(0.0);
        for key in [
            "library-preparing-retry",
            "library-preparing-back",
            "library-preparing-open",
            "library-preparing-adopt",
        ] {
            assert!(live(&rt, key), "{key}");
        }
        assert!(
            card_texts(&rt)
                .iter()
                .any(|t| t == "Could not open the library")
        );
        click(&mut rt, "library-preparing-back");
        assert!(rt.state.library_preparing.is_none());
        assert_eq!(rt.state.active_library_path().as_deref(), Some(a.as_path()));
        rt.frame(0.0);
        assert!(
            !live(&rt, "library-preparing"),
            "the library window is back"
        );
        let _ = std::fs::remove_dir_all(dir_a);
    }

    /// The failed-switch card never offers (or opens a second copy of) the library that is
    /// already open, and going back reports files dropped on the card instead of losing them.
    #[test]
    fn a_failed_switch_never_reopens_the_open_library_and_reports_dropped_files() {
        let (mut s, dir_a) = live_shell("switch-fail-recents");
        let a = s.active_library_path().unwrap();
        let other = dir_a.join("elsewhere.db");
        s.prefs.recent_libraries = vec![
            a.to_string_lossy().to_string(),
            other.to_string_lossy().to_string(),
        ];
        s.waker = Some(Arc::new(|| {}));
        // Switching to the open library is a no-op.
        s.begin_library_switch(a.clone());
        assert!(s.library_preparing.is_none(), "nothing to switch to");
        let bad = dir_a.join("not-a-db.db");
        std::fs::write(&bad, b"this is not a database at all, just text").unwrap();
        s.begin_library_switch(bad.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while s
            .library_preparing
            .as_ref()
            .is_some_and(|p| p.error.is_none())
        {
            assert!(std::time::Instant::now() < deadline);
            s.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        s.queue_import_until_library_opens(&[dir_a.join("dropped.png")]);
        let mut rt = runtime(s);
        rt.frame(0.0);
        assert!(
            live(&rt, "library-preparing-recent-0"),
            "the other recent is offered"
        );
        assert!(
            !live(&rt, "library-preparing-recent-1"),
            "the open library is not offered as a recent"
        );
        // Asking for the open library from the card goes back to it, no second copy.
        let before = Arc::as_ptr(rt.state.live_library.as_ref().unwrap());
        rt.state.retarget_library_open(a.clone());
        assert!(
            rt.state.library_preparing.is_none(),
            "back to the open library"
        );
        assert_eq!(Arc::as_ptr(rt.state.live_library.as_ref().unwrap()), before);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("1 dropped file was not imported")),
            "{:?}",
            rt.state.status_toast
        );
        let _ = std::fs::remove_dir_all(dir_a);
    }

    /// Asking for the open library while a switch is still running cancels the switch once
    /// it finishes, instead of installing the other library anyway.
    #[test]
    fn asking_for_the_open_library_during_a_running_switch_goes_back_to_it() {
        let (mut s, dir_a) = live_shell("switch-running-back");
        let a = s.active_library_path().unwrap();
        let before = Arc::as_ptr(s.live_library.as_ref().unwrap());
        let (lib_b, dir_b) = crate::library::tests::seeded_library("switch-running-back-b");
        let db_b = lib_b.db_path.clone();
        drop(lib_b);
        s.waker = Some(Arc::new(|| {}));
        s.begin_library_switch(db_b);
        assert!(s.library_open_job.is_some(), "the switch is running");
        s.retarget_library_open(a.clone());
        assert!(s.library_preparing.as_ref().unwrap().back_to_current);
        {
            let mut rt = runtime(std::mem::take(&mut s));
            rt.frame(0.0);
            assert!(
                card_texts(&rt)
                    .iter()
                    .any(|t| t.starts_with("Then back to")),
                "the card says the switch goes back: {:?}",
                card_texts(&rt)
            );
            s = rt.state;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while s.library_preparing.is_some() {
            assert!(std::time::Instant::now() < deadline);
            s.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        assert_eq!(s.active_library_path().as_deref(), Some(a.as_path()));
        assert_eq!(
            Arc::as_ptr(s.live_library.as_ref().unwrap()),
            before,
            "the open library was kept, not reopened or replaced"
        );
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// A writer holding a rollback-journal database makes the WAL switch fail at once and be
    /// retried; that wait is on the worker, never on the UI thread.
    #[test]
    fn a_writer_held_rollback_database_is_waited_for_on_the_worker_not_the_ui_thread() {
        let (mut s, dir_a) = live_shell("switch-writer-a");
        let (lib_b, dir_b) = crate::library::tests::seeded_library("switch-writer-b");
        let db_b = lib_b.db_path.clone();
        drop(lib_b);
        {
            let c = rusqlite::Connection::open(&db_b).unwrap();
            let mode: String = c
                .query_row("PRAGMA journal_mode = DELETE;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
        }
        let writer = rusqlite::Connection::open(&db_b).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        s.waker = Some(Arc::new(|| {}));
        let begun = std::time::Instant::now();
        s.begin_library_switch(db_b.clone());
        assert!(
            begun.elapsed() < std::time::Duration::from_millis(500),
            "the UI thread did not wait for the lock: {:?}",
            begun.elapsed()
        );
        assert!(s.library_open_job.is_some());
        // Still blocked (the writer holds it): the UI keeps polling without being stuck.
        for _ in 0..20 {
            s.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            s.library_preparing
                .as_ref()
                .is_some_and(|p| p.error.is_none()),
            "still retrying"
        );
        writer.execute_batch("COMMIT;").unwrap();
        drain_until_installed(&mut s);
        assert_eq!(s.active_library_path().as_deref(), Some(db_b.as_path()));
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn ctrl_q_is_the_quit_shortcut() {
        let cmd = Mods {
            cmd: true,
            ..Mods::default()
        };
        assert!(is_quit_shortcut(&key_event(Key::Command('q'), cmd)));
        let shifted = Mods { shift: true, ..cmd };
        assert!(!is_quit_shortcut(&key_event(Key::Command('q'), shifted)));
        assert!(!is_quit_shortcut(&key_event(
            Key::Text("q".into()),
            Mods::default()
        )));
        assert!(!is_quit_shortcut(&key_event(Key::Command('w'), cmd)));
    }

    #[test]
    fn closing_the_window_follows_keep_running_in_background() {
        let mut rt = Runtime::new(
            DesktopState::default(),
            |_s: &DesktopState, _cx: &mut Cx<DesktopState>| el(),
            (400.0, 300.0),
            Env::new(true, 1.0),
        );
        for (pref, tray, hides) in [
            (true, true, true),
            (false, true, false),
            (true, false, false),
        ] {
            tray_app::set_tray_live_for_test(Some(tray));
            rt.state.prefs.keep_running_in_background = pref;
            assert_eq!(
                tray_app::hides_on_close(
                    rt.state.prefs.keep_running_in_background,
                    tray_app::tray_is_live()
                ),
                hides
            );
            // Hide to the tray, or really quit: the same decision both close hooks take.
            assert_eq!(
                tray_app::close_would_quit(&rt.state),
                !hides,
                "pref {pref}, tray {tray}"
            );
            assert_eq!(
                tray_app::close_action(pref, tray),
                if hides {
                    tray_app::CloseAction::Hide
                } else {
                    tray_app::CloseAction::Quit
                }
            );
            let mut response = None;
            rt.update(|s, tx| response = Some(tray_app::on_close_request(s, tx)));
            assert_eq!(
                response,
                Some(rune::CloseResponse::Close),
                "never blocks the close"
            );
            rt.update(tray_app::on_close);
        }
        tray_app::set_tray_live_for_test(None);
    }

    // ── Quick Switcher ──────────────────────────────────────────────────────────────

    fn qs_keys(rt: &Runtime<DesktopState>, prefix: &str) -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|k| k.starts_with(prefix))
            .collect()
    }

    fn qs_key(rt: &mut Runtime<DesktopState>, key: Key, shift: bool) {
        rt.key(key_event(
            key,
            Mods {
                shift,
                ..Mods::default()
            },
        ));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
    }

    fn qs_open(tab: quick_switcher::SwitcherTab) -> Runtime<DesktopState> {
        let mut state = demo_state(true, ActiveView::AllItems);
        state.open_quick_switcher(tab);
        let mut rt = keyed_runtime(state);
        rt.frame(1.0 / 60.0);
        rt
    }

    #[test]
    fn ctrl_j_toggles_the_quick_switcher_and_excludes_the_palette() {
        let mut rt = keyed_runtime(demo_state(true, ActiveView::SetDetail));
        press(&mut rt, Key::Command('j'), false);
        assert!(rt.state.quick_switcher.open);
        assert!(rt.presented("quick-switcher-panel").is_some());
        assert_eq!(rt.presented_focus_key(), Some(quick_switcher::INPUT_KEY));
        // Ctrl+K swaps to the palette; Ctrl+J again closes nothing else.
        press(&mut rt, Key::Command('k'), false);
        assert!(rt.state.command_palette_open && !rt.state.quick_switcher.open);
        press(&mut rt, Key::Command('j'), false);
        assert!(rt.state.quick_switcher.open && !rt.state.command_palette_open);
        press(&mut rt, Key::Command('j'), false);
        assert!(!rt.state.quick_switcher.open, "Ctrl+J toggles it shut");
        // The palette action opens it too.
        rt.update(|s, _tx| s.toggle_quick_switcher());
        assert!(rt.state.quick_switcher.open);
        qs_key(&mut rt, Key::Escape, false);
        assert!(!rt.state.quick_switcher.open, "Escape closes");
        command_palette::apply_palette_action(
            &mut rt.state,
            command_palette::PaletteAction::OpenQuickSwitcher,
        );
        assert!(rt.state.quick_switcher.open && !rt.state.command_palette_open);
    }

    #[test]
    fn the_header_button_opens_and_closes_the_quick_switcher_when_there_is_room() {
        let mut state = demo_state(true, ActiveView::AllItems);
        state.sidebar_collapsed = true;
        state.inspector_open = false;
        let mut rt = keyed_runtime(state);
        click(&mut rt, "header-quick-switcher");
        assert!(rt.state.quick_switcher.open);
        assert!(rt.presented("quick-switcher-panel").is_some());
        // The scrim sits over the header: Escape (not the button) closes it.
        qs_key(&mut rt, Key::Escape, false);
        assert!(!rt.state.quick_switcher.open);
    }

    #[test]
    fn tab_switches_tabs_and_the_arrows_move_the_highlight() {
        use quick_switcher::SwitcherTab as T;
        let mut rt = qs_open(T::Folders);
        assert_eq!(rt.presented_focus_key(), Some(quick_switcher::INPUT_KEY));
        qs_key(&mut rt, Key::Tab, false);
        assert_eq!(rt.state.quick_switcher.tab, T::Tags);
        qs_key(&mut rt, Key::Tab, false);
        assert_eq!(rt.state.quick_switcher.tab, T::SmartFolders);
        qs_key(&mut rt, Key::Tab, true);
        assert_eq!(rt.state.quick_switcher.tab, T::Tags);
        assert_eq!(
            rt.presented_focus_key(),
            Some(quick_switcher::INPUT_KEY),
            "focus stays in the field"
        );
        // Clicking a tab works too.
        click(&mut rt, "quick-switcher-tab-folders");
        assert_eq!(rt.state.quick_switcher.tab, T::Folders);
        assert_eq!(rt.state.quick_switcher.selected, 0);
        qs_key(&mut rt, Key::Down, false);
        qs_key(&mut rt, Key::Down, false);
        assert_eq!(rt.state.quick_switcher.selected, 2);
        qs_key(&mut rt, Key::Up, false);
        assert_eq!(rt.state.quick_switcher.selected, 1);
        qs_key(&mut rt, Key::Up, false);
        qs_key(&mut rt, Key::Up, false);
        assert_eq!(
            rt.state.quick_switcher.selected,
            quick_switcher::folder_list(&rt.state).display.len() - 1,
            "Up wraps to the last row"
        );
    }

    #[test]
    fn typing_filters_and_enter_opens_the_folder_through_the_sidebar_path() {
        let mut rt = qs_open(quick_switcher::SwitcherTab::Folders);
        for ch in ["i", "c", "e"] {
            rt.key(text_key(ch));
        }
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.quick_switcher.query, "ice");
        let shown = qs_keys(&rt, "qs-folder-");
        // Iceland Ring Road (101) plus its ancestors Photography (1) and Travel (10).
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert!(rt.presented("qs-folder-101").is_some());
        qs_key(&mut rt, Key::Enter, false);
        assert!(!rt.state.quick_switcher.open);
        assert_eq!(rt.state.active_folder, Some(FolderId(101)));
        assert!(
            rt.state.sidebar_expanded.contains(&FolderId(10)),
            "ancestors are revealed"
        );
    }

    #[test]
    fn grid_shortcuts_never_fire_while_the_quick_switcher_is_open() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.select_single(ItemId(1));
        let dark = state.dark;
        let count = state.store.len();
        let mut rt = keyed_runtime(state);
        press(&mut rt, Key::Command('j'), false);
        for key in [
            Key::Delete,
            Key::Text("t".into()),
            Key::Text("3".into()),
            Key::Text("i".into()),
        ] {
            qs_key(&mut rt, key, false);
        }
        // The field takes the typing; none of it reached the grid.
        assert_eq!(rt.state.quick_switcher.query, "t3i");
        assert_eq!(rt.state.dark, dark, "T did not toggle the theme");
        assert_eq!(rt.state.store.len(), count, "Delete did not trash");
        assert_eq!(
            rt.state.selected_item,
            Some(ItemId(1)),
            "the grid selection is untouched"
        );
        assert!(!rt.state.inspector_editing_name);
        assert!(rt.state.quick_switcher.open);
    }

    fn actions_runtime() -> Runtime<DesktopState> {
        let mut state = demo_state(true, ActiveView::SetDetail);
        scene_actions(&mut state);
        state.select_single(ItemId(3));
        state.multi_selection = [ItemId(3), ItemId(4)].into_iter().collect();
        state.actions.open = true;
        let mut rt = keyed_runtime(state);
        rt.frame(1.0 / 60.0);
        rt
    }

    #[test]
    fn the_actions_panel_swallows_navigation_keys_and_enter_runs_nothing_unhighlighted() {
        let mut rt = actions_runtime();
        let selection = rt.state.multi_selection.clone();
        let selected = rt.state.selected_item;
        let undo_before = rt.state.undo.undo_len();
        for key in [
            Key::Left,
            Key::Right,
            Key::Home,
            Key::End,
            Key::PageDown,
            Key::PageUp,
            Key::Tab,
            Key::Enter,
            Key::Delete,
        ] {
            qs_key(&mut rt, key, false);
        }
        assert!(rt.state.actions.open, "the panel stays open");
        assert_eq!(
            rt.state.multi_selection, selection,
            "the grid selection is untouched"
        );
        assert_eq!(rt.state.selected_item, selected);
        assert!(!rt.state.viewer_open, "Enter did not open the selection");
        assert!(!rt.state.actions.running);
        assert_eq!(
            rt.state.undo.undo_len(),
            undo_before,
            "Enter on an empty search ran nothing"
        );
        // Up / Down move a visible highlight; only then does Enter run.
        qs_key(&mut rt, Key::Down, false);
        let highlighted = rt.state.actions.highlight.clone();
        assert!(highlighted.is_some(), "Down highlights the first action");
        assert_eq!(
            rt.state.selected_item, selected,
            "arrows moved the highlight, not the grid"
        );
        qs_key(&mut rt, Key::Enter, false);
        assert!(
            !rt.state.actions.open,
            "Enter ran the highlighted action and closed the panel"
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains('“')),
            "{:?}",
            rt.state.status_toast
        );
    }

    #[test]
    fn opening_the_actions_panel_closes_the_quick_switcher_and_the_palette() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.open_quick_switcher(quick_switcher::SwitcherTab::Folders);
        let mut rt = keyed_runtime(state);
        rt.state.open_actions_panel();
        rt.frame(1.0 / 60.0);
        rt.state.arbitrate_overlays();
        assert!(rt.state.actions.open && !rt.state.quick_switcher.open);
        rt.state.command_palette_open = true;
        rt.frame(1.0 / 60.0);
        rt.state.arbitrate_overlays();
        assert!(rt.state.command_palette_open && !rt.state.actions.open);
    }

    #[test]
    fn every_overlay_shortcut_closes_whatever_overlay_was_open() {
        use crate::overlays::Overlay;
        use rayon::prelude::*;
        let chord = |c: char, shift: bool| {
            key_event(
                Key::Command(c),
                Mods {
                    ctrl: true,
                    cmd: true,
                    shift,
                    ..Mods::default()
                },
            )
        };
        let openers = [
            (Overlay::CommandPalette, chord('k', false)),
            (Overlay::Preferences, chord(',', false)),
            (Overlay::QuickSwitcher, chord('j', false)),
            (Overlay::Actions, chord('k', true)),
        ];
        let pairs: Vec<(Overlay, Overlay, KeyEvent)> = Overlay::ALL
            .into_iter()
            .flat_map(|from| {
                openers
                    .iter()
                    .filter(move |(target, _)| from != *target)
                    .map(move |(target, ev)| (from, *target, ev.clone()))
            })
            .collect();
        let failures: Vec<String> = pairs
            .into_par_iter()
            .filter_map(|(from, target, ev)| {
                let mut state = demo_state(true, ActiveView::AllItems);
                match from {
                    Overlay::Preferences => state.open_settings(crate::state::SettingsTab::General),
                    Overlay::About => state.app_menu.about_open = true,
                    Overlay::Actions => state.open_actions_panel(),
                    Overlay::QuickSwitcher => {
                        state.open_quick_switcher(quick_switcher::SwitcherTab::Folders)
                    }
                    Overlay::CommandPalette => state.command_palette_open = true,
                    Overlay::AppMenu => state.app_menu.open = true,
                    Overlay::FilterPopover => state.filter_popover_open = true,
                    Overlay::HeaderMenu => {
                        state.toggle_header_menu(crate::header_menus::HeaderMenu::View)
                    }
                    Overlay::PluginMenu => state.plugin_toolbar_menu_open = true,
                    Overlay::RunnerPopover => state.runner_popover_open = true,
                    Overlay::RunnerPanel => state.runner_panel = Some("wd3-auto-tagger".into()),
                    Overlay::CrumbPopover => state.crumb_popover_open = true,
                    Overlay::LibrarySwitcher => state.library_switcher_open = true,
                }
                let mut rt = keyed_runtime(state);
                rt.frame(1.0 / 60.0);
                rt.state.arbitrate_overlays();
                assert_eq!(rt.state.open_overlays(), vec![from], "{from:?} alone");
                rt.key(ev);
                rt.frame(0.0);
                rt.frame(1.0 / 60.0);
                if rt.state.open_overlays() != vec![target] {
                    Some(format!(
                        "{target:?}'s shortcut over {from:?}: {:?}",
                        rt.state.open_overlays()
                    ))
                } else {
                    None
                }
            })
            .collect();
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn tag_rows_toggle_the_same_filter_the_header_bar_shows() {
        let mut rt = qs_open(quick_switcher::SwitcherTab::Tags);
        let kyoto = TagId(7);
        click(&mut rt, "qs-tag-7");
        assert_eq!(
            rt.state.filter.tags,
            vec![phoenix_core::TagPredicate::Has(kyoto)]
        );
        assert!(
            rt.state.quick_switcher.open,
            "picking a tag keeps the switcher open"
        );
        assert!(
            rt.presented("qs-chip-7").is_some(),
            "the active filter shows as a chip"
        );
        // The chip's flip and mode buttons edit the very same predicates.
        click(&mut rt, "qs-chip-flip-7");
        assert_eq!(
            rt.state.filter.tags,
            vec![phoenix_core::TagPredicate::Not(kyoto)]
        );
        click(&mut rt, "qs-chip-flip-7");
        click(&mut rt, "qs-tag-1");
        click(&mut rt, "qs-mode-any");
        assert_eq!(
            rt.state.filter.tags,
            vec![phoenix_core::TagPredicate::AnyOf(vec![kyoto, TagId(1)])]
        );
        click(&mut rt, "qs-mode-all");
        assert_eq!(
            rt.state.filter.tags,
            vec![
                phoenix_core::TagPredicate::Has(kyoto),
                phoenix_core::TagPredicate::Has(TagId(1))
            ]
        );
        // Closing the switcher leaves the filter applied, and the header chip is there.
        qs_key(&mut rt, Key::Escape, false);
        assert_eq!(rt.state.filter.tags.len(), 2);
        assert!(
            rt.presented("filter-active-tag-0").is_some(),
            "header filter bar shows it"
        );
        // Removing the header chip (what its handler does) clears the switcher's chip.
        rt.update(|s, _tx| {
            s.filter.tags.remove(0);
            s.open_quick_switcher(quick_switcher::SwitcherTab::Tags);
        });
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        for _ in 0..8 {
            rt.frame(0.25);
        }
        assert!(rt.presented("qs-chip-7").is_none());
        assert!(rt.presented("qs-chip-1").is_some());
        click(&mut rt, "qs-chip-remove-1");
        assert!(rt.state.filter.tags.is_empty());
        for _ in 0..8 {
            rt.frame(0.25);
        }
        assert!(
            rt.presented("quick-switcher-chips").is_none(),
            "no chips without a filter"
        );
    }

    #[test]
    fn a_54k_folder_list_materializes_only_a_viewport_and_keyboard_scroll_reaches_the_end() {
        let mut state = demo_state(true, ActiveView::AllItems);
        let mut folders = Vec::with_capacity(54_200);
        for c in 0..180u32 {
            folders.push(Folder {
                id: FolderId(c + 1),
                eagle_id: None,
                parent_id: None,
                name: format!("Creator {c}"),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 1,
                eagle_extra_json: None,
            });
            for s in 0..300u32 {
                let mut f = folders[c as usize * 301].clone();
                f.id = FolderId(1_000 + c * 300 + s);
                f.parent_id = Some(FolderId(c + 1));
                f.name = format!("Set {c}-{s}");
                folders.push(f);
            }
        }
        state.folders = folders;
        state.touch_folder_tree();
        state.open_quick_switcher(quick_switcher::SwitcherTab::Folders);
        let mut rt = keyed_runtime(state);
        rt.frame(1.0 / 60.0);
        let built = qs_keys(&rt, "qs-folder-").len();
        assert!(
            built > 5 && built < 60,
            "only a viewport of rows is built, got {built}"
        );
        // Jump to the last row with Up (wraps) and check the row is mounted and revealed.
        qs_key(&mut rt, Key::Up, false);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        let list = quick_switcher::folder_list(&rt.state);
        let last = list.index.rows[list.display.last().unwrap().idx as usize].folder_id;
        assert!(
            rt.presented(&format!("qs-folder-{}", last.0)).is_some(),
            "the last row scrolled into view"
        );
        assert!(qs_keys(&rt, "qs-folder-").len() < 60);
        // Tab away and back while scrolled to the end: the viewport resets with the list, the
        // highlighted first row is on screen again.
        qs_key(&mut rt, Key::Tab, false);
        qs_key(&mut rt, Key::Tab, true);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.quick_switcher.selected, 0);
        assert!(
            rt.presented("qs-folder-1").is_some(),
            "the first row is visible again after Tab"
        );
        // Scroll to the end again, then type: the first match (not a stale offset) is shown.
        qs_key(&mut rt, Key::Up, false);
        for ch in ["s", "e", "t", " ", "1", "7", "-", "5"] {
            rt.key(text_key(ch));
        }
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        let list = quick_switcher::folder_list(&rt.state);
        let first =
            list.index.rows[list.display[rt.state.quick_switcher.selected].idx as usize].folder_id;
        assert!(
            rt.presented(&format!("qs-folder-{}", first.0)).is_some(),
            "the highlighted first match is on screen after typing"
        );
        assert!(qs_keys(&rt, "qs-folder-").len() < 60);
    }

    #[test]
    fn shift_enter_excludes_then_flips_the_highlighted_tag() {
        let mut rt = qs_open(quick_switcher::SwitcherTab::Tags);
        // Unknown counts sort by name: `dusk` (5) is the first row.
        qs_key(&mut rt, Key::Enter, true);
        assert_eq!(
            rt.state.filter.tags,
            vec![phoenix_core::TagPredicate::Not(TagId(5))]
        );
        qs_key(&mut rt, Key::Enter, true);
        assert_eq!(
            rt.state.filter.tags,
            vec![phoenix_core::TagPredicate::Has(TagId(5))]
        );
        qs_key(&mut rt, Key::Enter, false);
        assert!(
            rt.state.filter.tags.is_empty(),
            "plain Enter toggles it out"
        );
        assert!(rt.state.quick_switcher.open);
    }

    #[test]
    fn ctrl_j_opens_the_switcher_over_the_viewer_and_blocks_viewer_keys() {
        let mut state = demo_state(true, ActiveView::SetDetail);
        state.viewer_open = true;
        let mut rt = keyed_runtime(state);
        press(&mut rt, Key::Command('j'), false);
        assert!(
            rt.state.quick_switcher.open,
            "Ctrl+J works with the viewer open"
        );
        assert!(rt.presented("quick-switcher-panel").is_some());
        // Viewer shortcuts (`L` = Favorite, `Space`) must not leak through.
        let zoom = rt.state.viewer_zoom;
        qs_key(&mut rt, Key::Text("l".into()), false);
        assert_eq!(rt.state.quick_switcher.query, "l");
        assert_eq!(rt.state.viewer_zoom, zoom);
        press(&mut rt, Key::Command('j'), false);
        assert!(!rt.state.quick_switcher.open);
        assert!(
            rt.state.viewer_open,
            "closing the switcher leaves the viewer open"
        );
    }

    #[test]
    fn live_tag_stats_load_counts_and_pin_the_highlight() {
        let (mut s, dir) = live_shell("qs-tag-stats");
        let lib = s.live_library.clone().unwrap();
        let alpha = lib.add_tag(ItemId(1), "alpha", 1).unwrap();
        lib.add_tag(ItemId(2), "alpha", 2).unwrap();
        let beta = lib.add_tag(ItemId(3), "beta", 3).unwrap();
        s.tag_catalog = lib.bootstrap().unwrap().tag_catalog;
        s.open_quick_switcher(quick_switcher::SwitcherTab::Tags);
        let stats = s
            .quick_switcher
            .tag_stats
            .clone()
            .expect("without a waker the stats load synchronously");
        assert_eq!(stats.counts.get(&alpha), Some(&2));
        assert_eq!(stats.counts.get(&beta), Some(&1));
        let expected: std::collections::HashMap<TagId, u32> = lib
            .top_tags(10_000)
            .into_iter()
            .map(|(id, _, _, n)| (id, n))
            .collect();
        for id in s.tag_catalog.keys() {
            assert_eq!(
                stats.counts.get(id).copied().unwrap_or(0),
                expected.get(id).copied().unwrap_or(0),
                "count of tag {id:?}"
            );
        }
        let top = quick_switcher::tag_list(&s);
        assert_eq!(
            top.rows[top.display[0] as usize].name, "alpha",
            "most used first"
        );
        // A tag nobody uses reads `Some(0)` once stats are loaded, `None` before.
        s.tag_catalog.insert(
            TagId(9_999),
            crate::state::TagDisplayInfo {
                name: "unused".into(),
                group: "General".into(),
            },
        );
        let list = quick_switcher::tag_list(&s);
        let unused = list.rows.iter().find(|r| r.id == TagId(9_999)).unwrap();
        assert_eq!(unused.count, Some(0));
        // Stats landing re-sorts the list; the highlight stays on the same tag.
        s.quick_switcher.tag_stats = None;
        let before = quick_switcher::tag_list(&s);
        assert!(before.rows.iter().all(|r| r.count.is_none()));
        let last = before.display.len() - 1;
        s.quick_switcher.selected = last;
        let pinned = before.rows[before.display[last] as usize].id;
        s.apply_tag_stats(stats);
        let after = quick_switcher::tag_list(&s);
        assert_eq!(
            after.rows[after.display[s.quick_switcher.selected] as usize].id,
            pinned
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tag_groups_ui_and_export_dialog_stay_within_bounds_at_1280_and_1440() {
        use phoenix_core::{TagGroup, TagGroupId, TagId};
        for (win_w, win_h) in [(1280.0_f32, 720.0_f32), (1440.0_f32, 900.0_f32)] {
            let mut state = demo_state(true, ActiveView::AllItems);
            state.tags_browser_open = true;
            state.tag_catalog.clear();
            state.tag_groups = vec![
                TagGroup {
                    id: TagGroupId(1),
                    name: "Very Long Concept Art & Reference Tag Group Name For Overflow Testing"
                        .into(),
                    color_hex: "#3E63DD".into(),
                    collapsed_by_default: false,
                },
                TagGroup {
                    id: TagGroupId(2),
                    name: "Lighting".into(),
                    color_hex: "#F76B15".into(),
                    collapsed_by_default: false,
                },
            ];
            state.tag_catalog.insert(
                TagId(101),
                crate::state::TagDisplayInfo {
                    name: "cinematic".into(),
                    group: state.tag_groups[0].name.clone(),
                },
            );
            state.tag_catalog.insert(
                TagId(102),
                crate::state::TagDisplayInfo {
                    name: "rim-light".into(),
                    group: "Lighting".into(),
                },
            );

            let mut rt = Runtime::new(state, view, (win_w, win_h), Env::new(true, 1.0));
            rt.frame(0.0);

            for key in [
                "tags-browser",
                "tags-browser-header",
                "tags-browser-new-group",
                "tags-browser-close",
                "tags-browser-group-header-0",
                "tags-browser-group-filter-0",
                "tags-browser-group-rename-0",
                "tags-browser-group-delete-0",
                "sidebar-tag-groups-label-text",
                "tag-group-1",
                "tag-group-2",
            ] {
                let r = rect(&rt, key);
                assert!(
                    r[0] >= -0.5 && r[0] + r[2] <= win_w + 0.5,
                    "{key} overflowed horizontally at {win_w}x{win_h}: {r:?}"
                );
            }

            // Also verify the Export dialog with `.eaglepack` button fits inside the window.
            rt.update(|s, _| s.open_dialog(crate::dialogs::Dialog::Export));
            rt.frame(0.1);
            let btn = rect(&rt, "export-eaglepack");
            assert!(
                btn[0] >= -0.5 && btn[0] + btn[2] <= win_w + 0.5 && btn[2] > 20.0,
                "export-eaglepack out of bounds at {win_w}x{win_h}: {btn:?}"
            );
        }
    }

    #[test]
    fn a_very_long_tag_group_name_never_pushes_the_group_actions_out_of_the_browser() {
        use phoenix_core::{TagGroup, TagGroupId, TagId};
        let name = "Concept Art And Reference ".repeat(7);
        assert!(name.len() > 150);
        let mut state = demo_state(true, ActiveView::AllItems);
        state.tags_browser_open = true;
        state.tag_catalog.clear();
        state.tag_groups = vec![TagGroup {
            id: TagGroupId(1),
            name: name.clone(),
            color_hex: "#3E63DD".into(),
            collapsed_by_default: false,
        }];
        state.tag_catalog.insert(
            TagId(101),
            crate::state::TagDisplayInfo {
                name: "cinematic".into(),
                group: name,
            },
        );
        let mut rt = Runtime::new(state, view, (1280.0, 720.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let browser = rect(&rt, "tags-browser");
        let mut left = rect(&rt, "tags-browser-group-toggle-0");
        assert!(left[2] > 40.0, "the name keeps some room: {left:?}");
        for key in [
            "tags-browser-group-filter-0",
            "tags-browser-group-rename-0",
            "tags-browser-group-delete-0",
        ] {
            let r = rect(&rt, key);
            assert!(r[2] > 20.0, "{key} is squeezed: {r:?}");
            assert!(
                r[0] >= left[0] + left[2] - 0.5 && r[0] + r[2] < browser[0] + browser[2],
                "{key} {r:?} overlaps {left:?} or leaves {browser:?}"
            );
            left = r;
        }
    }
}
