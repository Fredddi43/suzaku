//! The Preferences sections added by the overhaul: Sidebar, Controls, Notifications, Password,
//! Auto-Import, AI Models and Developer. The older sections stay in `settings.rs`; the card,
//! row and control helpers are shared from there.

use phoenix_core::ItemId;
use rune::{Color, TextEdit, Tx, col, el, icon, row, text, text_input};

use crate::assets;
use crate::prefs_ext::{FolderDoubleClick, FolderOpenClick, FolderTreeSort, ItemDoubleClick};
use crate::settings::{
    card, field_label, segmented_control, setting_row, setting_row_stacked, small_button,
    status_badge_green, toggle_switch,
};
use crate::state::{DesktopState, ViewerWheelMode};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_META, TYPE_MICRO, TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD, TYPE_SUBHEAD,
    rgba,
};

pub(crate) fn divider(theme: &PhoenixTheme) -> rune::El {
    el().w_full().h(1.0).fill(theme.border)
}

pub(crate) fn card_title(label: &'static str, theme: &PhoenixTheme) -> rune::El {
    text(label).font(TYPE_SUBHEAD).color(theme.text_primary)
}

pub(crate) fn tab_body() -> rune::El {
    col().w_full().min_w(0.0).gap(14.0)
}

/// A switch row bound to one boolean of `DesktopState`: `get` reads it, `flip` toggles and saves.
fn switch_row(
    key: &'static str,
    title: &'static str,
    desc: &'static str,
    on: bool,
    theme: &PhoenixTheme,
    flip: fn(&mut DesktopState),
) -> rune::El {
    setting_row(
        title,
        desc,
        toggle_switch(key, title, on, theme, move |s: &mut DesktopState| {
            flip(s);
            s.save_prefs();
        }),
        theme,
    )
}

// ── Sidebar ──────────────────────────────────────────────────────────────────────────────

pub fn sidebar_tab(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let sb = &state.prefs.sidebar;
    tab_body()
        .child(
            card(theme)
                .key("settings-sidebar-rows")
                .child(card_title("What the Sidebar Shows", theme))
                .child(switch_row(
                    "set-sidebar-counts",
                    "Show Item Counts",
                    "Trailing item counts on the smart views, pinned folders and the folder tree.",
                    sb.show_counts,
                    theme,
                    |s| s.prefs.sidebar.show_counts = !s.prefs.sidebar.show_counts,
                ))
                .child(divider(theme))
                .child(switch_row(
                    "set-sidebar-tools",
                    "Show Library Tools",
                    "The All Tags, Untagged, Duplicates and Random Folder rows.",
                    sb.show_tools,
                    theme,
                    |s| s.prefs.sidebar.show_tools = !s.prefs.sidebar.show_tools,
                ))
                .child(divider(theme))
                .child(switch_row(
                    "set-sidebar-smart-folders",
                    "Show Smart Folders",
                    "The saved Smart Folders section.",
                    sb.show_smart_folders,
                    theme,
                    |s| s.prefs.sidebar.show_smart_folders = !s.prefs.sidebar.show_smart_folders,
                ))
                .child(divider(theme))
                .child(switch_row(
                    "set-sidebar-pinned",
                    "Show Pinned Folders",
                    "The Pinned section above the folder tree.",
                    sb.show_pinned,
                    theme,
                    |s| s.prefs.sidebar.show_pinned = !s.prefs.sidebar.show_pinned,
                )),
        )
        .child(
            card(theme)
                .key("settings-sidebar-folders")
                .child(card_title("Folder Tree", theme))
                .child(setting_row_stacked(
                    "Folder Order",
                    "How sibling folders are ordered. Manual follows the library's own order.",
                    segmented_control(
                        "set-sidebar-sort",
                        sb.folder_sort,
                        &[
                            (FolderTreeSort::Manual.label(), FolderTreeSort::Manual),
                            (FolderTreeSort::Name.label(), FolderTreeSort::Name),
                            (FolderTreeSort::MostItems.label(), FolderTreeSort::MostItems),
                            (FolderTreeSort::Recent.label(), FolderTreeSort::Recent),
                        ],
                        theme,
                        |s: &mut DesktopState, sort| {
                            s.prefs.sidebar.folder_sort = sort;
                            s.touch_folder_rows();
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(divider(theme))
                .child(setting_row_stacked(
                    "Double-Click a Folder",
                    "What a double click on a folder row does after the first click opened it.",
                    segmented_control(
                        "set-sidebar-double-click",
                        sb.folder_double_click,
                        &[
                            ("Expand / Collapse", FolderDoubleClick::ToggleExpand),
                            ("Nothing", FolderDoubleClick::Nothing),
                        ],
                        theme,
                        |s: &mut DesktopState, mode| {
                            s.prefs.sidebar.folder_double_click = mode;
                            s.save_prefs();
                        },
                    ),
                    theme,
                )),
        )
}

// ── Controls ─────────────────────────────────────────────────────────────────────────────

/// Runs the Controls → Double-Click action for `id` (the grid and list item handlers).
pub fn item_double_click(state: &mut DesktopState, id: ItemId, tx: &mut Tx) {
    match state.prefs.controls.item_double_click {
        ItemDoubleClick::OpenViewer => state.open_viewer_pointer(id),
        ItemDoubleClick::OpenDefaultApp => crate::viewer::open_item_external(state, tx, id),
        ItemDoubleClick::RevealInFileManager => crate::viewer::reveal_item(state, tx, id),
        ItemDoubleClick::Nothing => {}
    }
}

pub fn controls_tab(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let controls = &state.prefs.controls;
    tab_body()
        .child(
            card(theme)
                .key("settings-controls-selection")
                .child(card_title("Selection", theme))
                .child(setting_row(
                    "Sticky Multiselect",
                    "Once 2+ items are selected, clicking another item adds or toggles it without holding Ctrl. Press Esc or click empty canvas to exit.",
                    toggle_switch(
                        "set-sticky-multi",
                        "Sticky Multiselect",
                        state.prefs.sticky_multiselect,
                        theme,
                        |s: &mut DesktopState| {
                            s.prefs.sticky_multiselect = !s.prefs.sticky_multiselect;
                            s.save_prefs();
                        },
                    ),
                    theme,
                )),
        )
        .child(
            card(theme)
                .key("settings-controls-items")
                .child(card_title("Items & Mouse", theme))
                .child(setting_row_stacked(
                    "Double-Click an Item",
                    "What a double click on a thumbnail or list row does.",
                    segmented_control(
                        "set-item-double-click",
                        controls.item_double_click,
                        &ItemDoubleClick::ALL.map(|a| (a.label(), a)),
                        theme,
                        |s: &mut DesktopState, action| {
                            s.prefs.controls.item_double_click = action;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(divider(theme))
                .child(setting_row_stacked(
                    "Open Folders With",
                    "How a folder card in the grid and a folder row in the sidebar opens. With Double Click, a single click does nothing.",
                    segmented_control(
                        "set-open-folders",
                        controls.open_folders,
                        &FolderOpenClick::ALL.map(|a| (a.label(), a)),
                        theme,
                        |s: &mut DesktopState, mode| {
                            s.prefs.controls.open_folders = mode;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(divider(theme))
                .child(setting_row_stacked(
                    "Grid Scroll Speed",
                    "How far one mouse-wheel notch scrolls the item grid.",
                    segmented_control(
                        "set-grid-wheel-speed",
                        (controls.wheel_speed() * 100.0).round() as i32,
                        &crate::prefs_ext::ControlPrefs::WHEEL_SPEEDS
                            .map(|(label, v)| (label, (v * 100.0).round() as i32)),
                        theme,
                        |s: &mut DesktopState, pct| {
                            s.prefs.controls.grid_wheel_speed = pct as f32 / 100.0;
                            s.save_prefs();
                        },
                    ),
                    theme,
                )),
        )
        .child(
            card(theme)
                .key("settings-controls-viewer")
                .child(card_title("Viewer", theme))
                .child(setting_row_stacked(
                    "Mousewheel Behavior",
                    "Choose whether scrolling the wheel inside the Viewer zooms (default) or steps Previous/Next. Hold Ctrl or Alt to temporarily invert.",
                    segmented_control(
                        "set-wheel-mode",
                        state.prefs.viewer_wheel_mode,
                        &[
                            ("Zoom (Default)", ViewerWheelMode::Zoom),
                            ("Prev / Next", ViewerWheelMode::Navigate),
                        ],
                        theme,
                        |s: &mut DesktopState, mode| {
                            s.prefs.viewer_wheel_mode = mode;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(divider(theme))
                .child(setting_row_stacked(
                    "Arrow Keys on Videos",
                    "While a video plays in the Viewer, Left / Right seek ±5 s like VLC, or always step to the Previous / Next item.",
                    segmented_control(
                        "set-video-arrows",
                        state.prefs.video_arrow_seek,
                        &[("Seek ±5s (VLC)", true), ("Prev / Next Item", false)],
                        theme,
                        |s: &mut DesktopState, seek| {
                            s.prefs.video_arrow_seek = seek;
                            s.save_prefs();
                        },
                    ),
                    theme,
                )),
        )
}

// ── Notifications ────────────────────────────────────────────────────────────────────────

pub fn notifications_tab(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let n = &state.prefs.notifications;
    tab_body().child(
        card(theme)
            .key("settings-notifications")
            .child(card_title("Show a Toast When…", theme))
            .child(switch_row(
                "set-notify-import",
                "Files Finish Importing",
                "The summary after importing files, pasted paths or dropped files.",
                n.import_done,
                theme,
                |s| s.prefs.notifications.import_done = !s.prefs.notifications.import_done,
            ))
            .child(divider(theme))
            .child(switch_row(
                "set-notify-duplicates",
                "Imported Files Are Duplicates",
                "Mention files that were already in the library. Failures are always shown.",
                n.duplicates,
                theme,
                |s| s.prefs.notifications.duplicates = !s.prefs.notifications.duplicates,
            ))
            .child(divider(theme))
            .child(switch_row(
                "set-notify-auto-import",
                "Auto-Import Adds Files",
                "The summary after a watched folder's new files were imported.",
                n.auto_import,
                theme,
                |s| s.prefs.notifications.auto_import = !s.prefs.notifications.auto_import,
            ))
            .child(divider(theme))
            .child(switch_row(
                "set-notify-eagle-sync",
                "A Library Syncs",
                "Announce changes pulled in from the app this library was imported from. A manual sync still reports back.",
                n.eagle_sync,
                theme,
                |s| s.prefs.notifications.eagle_sync = !s.prefs.notifications.eagle_sync,
            ))
            .child(divider(theme))
            .child(switch_row(
                "set-notify-auto-tag",
                "Auto-Tagging Finishes",
                "The result after auto-tagging the selection.",
                n.auto_tag,
                theme,
                |s| s.prefs.notifications.auto_tag = !s.prefs.notifications.auto_tag,
            )),
    )
}

// ── Developer ────────────────────────────────────────────────────────────────────────────

/// The data folder: the directory that holds the library database and `desktop_settings.json`.
fn data_dir() -> Option<std::path::PathBuf> {
    crate::library::LiveLibrary::user_dir()
}

/// A plain-text diagnostics report for bug reports: no library contents, only versions, paths
/// and counts.
pub fn diagnostics_report(state: &DesktopState) -> String {
    let library = state
        .active_library_path()
        .map_or_else(|| "(none)".to_string(), |p| p.display().to_string());
    format!(
        "Suzaku {}\nOS: {} {}\nLibrary: {}\nItems: {}  Folders: {}  Tags: {}\nData folder: {}\nPlugins enabled: {}\nRead-only mode: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        library,
        state.total_items,
        state.folders.len(),
        state.tag_catalog.len(),
        data_dir().map_or_else(|| "(unknown)".to_string(), |p| p.display().to_string()),
        crate::plugins::count_enabled_plugins(state),
        state.is_read_only(),
    )
}

pub fn developer_tab(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let data = data_dir().map_or_else(|| "Unavailable".to_string(), |p| p.display().to_string());
    let library = state.active_library_path().map_or_else(
        || "No library open".to_string(),
        |p| p.display().to_string(),
    );
    let path_line = |key: &'static str, value: String| {
        text(value)
            .key(key)
            .font(TYPE_META)
            .color(theme.text_secondary)
            .w_full()
            .wrap()
    };
    tab_body()
        .child(
            card(theme)
                .key("settings-developer-about")
                .child(card_title("This Install", theme))
                .child(setting_row(
                    "Version",
                    concat!("Suzaku ", env!("CARGO_PKG_VERSION")),
                    small_button("set-dev-copy", "Copy Diagnostics", &assets::COPY, theme)
                        .on_press_tx(|s: &mut DesktopState, tx: &mut Tx| {
                            tx.copy(diagnostics_report(s));
                            s.status_toast = Some("Copied diagnostics to the clipboard".to_string());
                        }),
                    theme,
                ))
                .child(divider(theme))
                .child(
                    col()
                        .w_full()
                        .gap(3.0)
                        .child(text("Data Folder").font(crate::theme::TYPE_BODY_MEDIUM).color(theme.text_primary))
                        .child(path_line("set-dev-data-path", data))
                        .child(
                            text("Holds the library database, desktop_settings.json and the daemon log.")
                                .font(TYPE_MICRO)
                                .color(theme.text_tertiary)
                                .w_full()
                                .wrap(),
                        )
                        .child(
                            row().pt(6.0).child(
                                small_button(
                                    "set-dev-open-data",
                                    "Open Data Folder",
                                    &assets::FOLDER_OPEN,
                                    theme,
                                )
                                .on_press_tx(|s: &mut DesktopState, tx: &mut Tx| {
                                    match data_dir() {
                                        Some(dir) => {
                                            let _ = tx.reveal_path(dir);
                                        }
                                        None => {
                                            s.status_toast =
                                                Some("The data folder is unavailable".to_string());
                                        }
                                    }
                                }),
                            ),
                        ),
                )
                .child(divider(theme))
                .child(
                    col()
                        .w_full()
                        .gap(3.0)
                        .child(text("Active Library").font(crate::theme::TYPE_BODY_MEDIUM).color(theme.text_primary))
                        .child(path_line("set-dev-library-path", library)),
                ),
        )
        .child(
            card(theme)
                .key("settings-developer-plugins")
                .child(card_title("Plugin Development", theme))
                .child(setting_row(
                    "Plugins Folder",
                    "Plugins load from disk; reload after editing a plugin's files.",
                    row()
                        .gap(ui::GAP_INLINE)
                        .child(
                            small_button(
                                "set-dev-open-plugins",
                                "Open Folder",
                                &assets::FOLDER_OPEN,
                                theme,
                            )
                            .on_press(crate::plugins::open_plugins_folder),
                        )
                        .child(
                            small_button("set-dev-reload-plugins", "Reload", &assets::REFRESH, theme)
                                .on_press(|s: &mut DesktopState| {
                                    crate::plugins::begin_plugin_scan(s, true);
                                }),
                        ),
                    theme,
                )),
        )
        .child(
            row()
                .w_full()
                .px(4.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .child(icon(&assets::INFO_CIRCLE, 13.0).color(theme.text_tertiary))
                .child(
                    text("Reveal actions open your system file manager.")
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                ),
        )
}

// ── Sections filled in below ─────────────────────────────────────────────────────────────

/// One masked password input row with a micro label above it.
pub(crate) fn password_field(
    label: &'static str,
    key: &'static str,
    edit: &TextEdit,
    bind: fn(&mut DesktopState) -> &mut TextEdit,
    theme: &PhoenixTheme,
) -> rune::El {
    col()
        .w_full()
        .gap(5.0)
        .child(field_label(label, theme))
        .child(
            row()
                .w_full()
                .h(32.0)
                .px(10.0)
                .center_y()
                .radius(7.0)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text_input(edit, TYPE_META)
                        .key(key)
                        .label(label)
                        .single_line()
                        .secure()
                        .h(24.0)
                        .align_y(rune::Align::Center)
                        .grow(1.0)
                        .min_w(0.0)
                        .fill(rune::Color::TRANSPARENT)
                        .focusable(true)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .on_edit(bind),
                ),
        )
}

pub fn password_tab(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let has = state.has_password();
    let busy = state.lock.busy;
    let mut form = card(theme)
        .key("settings-password")
        .child(card_title("Library Password", theme))
        .child(setting_row(
            if has {
                "Password lock is on"
            } else {
                "Password lock is off"
            },
            "Require a password at launch. Sync and imports continue while locked.",
            if has {
                status_badge_green("● On", theme)
            } else {
                row()
                    .h(24.0)
                    .px(9.0)
                    .center()
                    .radius(ui::RADIUS_PANEL)
                    .fill(theme.ctl)
                    .border(1.0, theme.border)
                    .child(
                        text("Off")
                            .font(TYPE_MICRO_SEMIBOLD)
                            .color(theme.text_secondary),
                    )
            },
            theme,
        ))
        .child(divider(theme));
    if has {
        form = form.child(password_field(
            "Current password",
            "set-lock-current",
            &state.lock.current_password,
            |s| &mut s.lock.current_password,
            theme,
        ));
    }
    form = form
        .child(password_field(
            if has { "New password" } else { "Password" },
            "set-lock-new",
            &state.lock.new_password,
            |s| &mut s.lock.new_password,
            theme,
        ))
        .child(password_field(
            "Confirm password",
            "set-lock-confirm",
            &state.lock.confirm_password,
            |s| &mut s.lock.confirm_password,
            theme,
        ))
        .children(state.lock.setup_error.clone().map(|e| {
            text(e)
                .key("set-lock-error")
                .font(TYPE_META)
                .color(rgba(248, 113, 113, 1.0))
                .w_full()
                .wrap()
        }));
    if let Some(why) = state.password_changes_blocked() {
        form = form
            .child(
                text(why)
                    .key("set-lock-blocked")
                    .font(TYPE_META)
                    .color(rgba(248, 113, 113, 1.0))
                    .w_full()
                    .wrap(),
            )
            .child(
                small_button(
                    "set-lock-retry-read",
                    "Retry reading settings",
                    &assets::INFO_CIRCLE,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.retry_settings_read()),
            );
    }
    let mut buttons = row().gap(ui::GAP_ROW).child(
        small_button(
            "set-lock-save",
            if busy {
                "Working…"
            } else if has {
                "Change Password"
            } else {
                "Set Password"
            },
            &assets::LOCK,
            theme,
        )
        .on_press(|s: &mut DesktopState| s.submit_set_password()),
    );
    if has {
        buttons = buttons.child(
            small_button("set-lock-remove", "Remove Password", &assets::TRASH, theme)
                .on_press(|s: &mut DesktopState| s.submit_remove_password()),
        );
    }
    form = form.child(buttons);

    let locking = card(theme)
        .key("settings-password-locking")
        .child(card_title("Locking", theme))
        .child(setting_row(
            "Lock Now",
            &format!(
                "Hide the library behind the password right away ({}).",
                state.shortcut_for(crate::state::ShortcutAction::LockNow).display_label()
            ),
            small_button("set-lock-now", "Lock Now", &assets::LOCK, theme)
                .on_press(|s: &mut DesktopState| s.lock_now()),
            theme,
        ))
        .child(divider(theme))
        .child(setting_row(
            "Lock When Hidden to Tray",
            "Closing the window to the system tray locks Suzaku again.",
            toggle_switch(
                "set-lock-on-hide",
                "Lock When Hidden to Tray",
                state.prefs.lock.lock_on_hide,
                theme,
                |s: &mut DesktopState| s.toggle_lock_on_hide(),
            ),
            theme,
        ))
        .child(divider(theme))
        .child(
            row()
                .w_full()
                .gap(ui::GAP_ROW)
                .items_start()
                .child(icon(&assets::INFO_CIRCLE, 13.0).color(theme.text_tertiary))
                .child(
                    text("This is a screen lock for the Suzaku window only. It does not encrypt the library files on disk. The background daemon (including its HTTP routes), mobile pairing, the MCP server and Auto-Import keep working while locked, and anyone with access to your files can remove the lock by deleting desktop_settings.json. Tray actions that change data or settings are blocked until you unlock.")
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    tab_body().child(form).child(locking)
}

pub fn auto_import_tab(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let folders = &state.prefs.auto_import.folders;
    let watching = state.auto_import.watching().len();
    let status = if state.live_library.is_none() {
        "Open a library to start watching.".to_string()
    } else if state.is_read_only() {
        "Read-Only Mode is on: watching is paused.".to_string()
    } else if folders.is_empty() {
        "No folders yet. Add one to import new files automatically.".to_string()
    } else {
        format!("Watching {watching} of {} folder(s).", folders.len())
    };
    let mut list = card(theme)
        .key("settings-auto-import")
        .child(card_title("Watched Folders", theme))
        .child(
            text(status)
                .key("set-watch-status")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        );
    for (index, folder) in folders.iter().enumerate() {
        // The watcher thread reports problems (missing folder, refused path); no disk access here.
        let problem = match state.watch_status(folder) {
            crate::auto_import::WatchStatus::Failed(reason) => Some(reason),
            _ => None,
        };
        let confirming = state.auto_import.confirm_remove.as_deref() == Some(folder.path.as_str());
        let folder_path = folder.path.clone();
        let controls = if confirming {
            let confirm_path = folder_path.clone();
            row()
                .gap(6.0)
                .center_y()
                .child(
                    row()
                        .key(format!("set-watch-remove-cancel-{index}"))
                        .h(26.0)
                        .px(8.0)
                        .center()
                        .radius(ui::RADIUS_SMALL)
                        .role("button")
                        .label(format!("Cancel removing {}", folder.path))
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .border(1.0, theme.border)
                        .on_press(|s: &mut DesktopState| {
                            s.auto_import.confirm_remove = None;
                        })
                        .child(
                            text("Cancel")
                                .font(TYPE_MICRO_CONTROL)
                                .color(theme.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("set-watch-remove-confirm-{index}"))
                        .h(26.0)
                        .px(9.0)
                        .center()
                        .radius(ui::RADIUS_SMALL)
                        .role("button")
                        .label(format!("Confirm removing {}", folder.path))
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.destructive)
                        .hover_brightness(1.08)
                        .on_press(move |s: &mut DesktopState| {
                            if let Some(pos) = s
                                .prefs
                                .auto_import
                                .folders
                                .iter()
                                .position(|f| f.path == confirm_path)
                            {
                                s.remove_watched_folder(pos);
                            } else {
                                s.auto_import.confirm_remove = None;
                            }
                        })
                        .child(text("Remove").font(TYPE_MICRO_SEMIBOLD).color(Color::WHITE)),
                )
        } else {
            let ask_path = folder_path.clone();
            row()
                .gap(10.0)
                .center_y()
                .child(
                    small_button(
                        format!("watch-rules-{index}"),
                        "Rules",
                        &assets::FOLDER_SIMPLE,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| s.edit_watch(index, false)),
                )
                .child(toggle_switch(
                    format!("set-watch-toggle-{index}"),
                    format!("Watch {}", folder.path),
                    folder.enabled,
                    theme,
                    move |s: &mut DesktopState| s.toggle_watched_folder(index),
                ))
                .child(
                    el().key(format!("set-watch-remove-{index}"))
                        .size(26.0, 26.0)
                        .radius(ui::RADIUS_SMALL)
                        .center()
                        .role("button")
                        .label(format!("Stop watching {}", folder.path))
                        .focusable(true)
                        .hover_fill(theme.hover)
                        .on_press(move |s: &mut DesktopState| {
                            s.auto_import.confirm_remove = Some(ask_path.clone());
                        })
                        .child(icon(&assets::X_MARK, 12.0).color(theme.text_secondary)),
                )
        };
        list = list.child(divider(theme)).child(
            row()
                .key(format!("set-watch-row-{index}"))
                .w_full()
                .min_w(0.0)
                .gap(10.0)
                .center_y()
                .child(icon(&assets::FOLDER_DOWNLOAD, ui::ICON_ROW).color(theme.text_secondary))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .shrink()
                        .gap(2.0)
                        .child(
                            text(folder.path.clone())
                                .font(crate::theme::TYPE_BODY_MEDIUM)
                                .color(theme.text_primary)
                                .w_full()
                                .wrap(),
                        )
                        .children(problem.map(|reason| {
                            text(reason)
                                .font(TYPE_MICRO)
                                .color(rgba(248, 113, 113, 1.0))
                                .w_full()
                                .wrap()
                        })),
                )
                .child(controls),
        );
        if !state.auto_import.editor.enable
            && state.auto_import.editor.path.as_deref() == Some(folder.path.as_str())
        {
            list = list.child(watch_editor(state, theme));
        } else if let Some(rules) = &folder.rules {
            let destination = rules
                .target
                .as_ref()
                .map_or("Unsorted", |t| t.name.as_str());
            let mirror = if rules.mirror {
                " · Mirror subfolders"
            } else {
                ""
            };
            let tags = if rules.tags.is_empty() {
                String::new()
            } else {
                format!(" · {}", rules.tags.join(", "))
            };
            list = list.child(
                text(format!("{destination}{mirror}{tags}"))
                    .font(TYPE_META)
                    .color(theme.text_secondary)
                    .w_full()
                    .wrap(),
            );
        }
    }
    if state.auto_import.editor.enable
        && let Some(pending_path) = state.auto_import.editor.path.as_deref()
    {
        list = list
            .child(divider(theme))
            .child(
                row()
                    .key("set-watch-pending")
                    .w_full()
                    .min_w(0.0)
                    .gap(10.0)
                    .center_y()
                    .child(icon(&assets::FOLDER_DOWNLOAD, ui::ICON_ROW).color(theme.text_secondary))
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .shrink()
                            .gap(2.0)
                            .child(
                                text(pending_path.to_owned())
                                    .font(crate::theme::TYPE_BODY_MEDIUM)
                                    .color(theme.text_primary)
                                    .w_full()
                                    .wrap(),
                            )
                            .child(
                                text("New watch · not saved yet")
                                    .font(TYPE_MICRO)
                                    .color(theme.text_tertiary)
                                    .w_full()
                                    .wrap(),
                            ),
                    ),
            )
            .child(watch_editor(state, theme));
    }
    list = list.child(divider(theme)).child(row().child(
        small_button("set-watch-add", "Add Folder…", &assets::PLUS, theme).on_press_tx(
            |s: &mut DesktopState, tx: &mut Tx| {
                let Some(library) = s.live_library.as_ref().map(std::sync::Arc::downgrade) else {
                    s.status_toast = Some("Open a library before adding a watch.".into());
                    return;
                };
                tx.open_folder(
                    rune::FileDialogOptions {
                        title: "Watch a folder for new files".to_string(),
                        ..rune::FileDialogOptions::default()
                    },
                    move |s: &mut DesktopState, result, _tx| {
                        let same = s.live_library.as_ref().is_some_and(|current| {
                            library.ptr_eq(&std::sync::Arc::downgrade(current))
                        });
                        if let Ok(Some(dir)) = result
                            && same
                            && s.settings_open
                            && s.settings_tab == crate::state::SettingsTab::AutoImport
                            && !s.lock.locked
                            && s.library_preparing.is_none()
                        {
                            s.configure_new_watch(&dir);
                        }
                    },
                );
            },
        ),
    ));
    let how = card(theme)
        .key("settings-auto-import-how")
        .child(card_title("Import rules", theme))
        .child(
            text("New watches belong to the current library and are saved when you click Save and enable. Without a destination, files go to Unsorted unless you mirror subfolders.")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
        .child(
            text("Rules apply to new items only. Existing duplicates keep their folders and tags. Originals stay in place. Hidden files and partial downloads are skipped.")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        );
    tab_body().child(list).child(how)
}

fn watch_editor(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    use crate::dialogs::PickTarget;
    let draft = &state.auto_import.editor;
    let destination = draft.target.as_ref().map_or_else(
        || "Unsorted".into(),
        |target| {
            let path = state.folder_ancestor_path(phoenix_core::FolderId(target.id));
            if path.is_empty() {
                target.name.clone()
            } else {
                format!("{path} / {}", target.name)
            }
        },
    );
    let mut panel = col()
        .key("watch-editor")
        .w_full()
        .gap(8.0)
        .child(
            text(format!("Destination · {destination}"))
                .font(TYPE_META)
                .color(theme.text_primary)
                .w_full()
                .wrap(),
        )
        .child(form_field(
            "Find a destination folder",
            "watch-target-search",
            "Folder name",
            &draft.search,
            |s| &mut s.auto_import.editor.search,
            theme,
        ))
        .child(
            small_button("watch-unfiled", "Unsorted", &assets::FOLDER_SIMPLE, theme)
                .on_press(|s: &mut DesktopState| s.auto_import.editor.target = None),
        );
    const PAGE: usize = 5;
    let start = if draft.search.text == draft.page_query {
        draft.offset
    } else {
        0
    };
    let choices = state.folder_matches(&draft.search.text, &Default::default(), start + PAGE + 1);
    let more = choices.len() > start + PAGE;
    for choice in choices.into_iter().skip(start).take(PAGE) {
        let PickTarget::Folder(id) = choice.target else {
            continue;
        };
        let Some(folder) = state.folder(id) else {
            continue;
        };
        let target = crate::prefs_ext::WatchTarget::from(folder);
        panel = panel.child(
            el().key(format!("watch-dest-{}", id.0))
                .w_full()
                .px(6.0)
                .py(4.0)
                .role("button")
                .label(choice.title.clone())
                .focusable(true)
                .hover_fill(theme.hover)
                .on_press(move |s: &mut DesktopState| {
                    s.auto_import.editor.target = Some(target.clone())
                })
                .child(
                    text(format!("{} · {}", choice.title, choice.subtitle))
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .w_full()
                        .wrap(),
                ),
        );
    }
    if start > 0 || more {
        let mut pages = row().gap(8.0);
        for (button, label, offset) in [
            ("watch-prev", "Previous folders", start.checked_sub(PAGE)),
            ("watch-next", "More folders", more.then_some(start + PAGE)),
        ] {
            if let Some(offset) = offset {
                pages = pages.child(
                    small_button(button, label, &assets::FOLDER_SIMPLE, theme).on_press(
                        move |s: &mut DesktopState| {
                            let draft = &mut s.auto_import.editor;
                            draft.offset = offset;
                            draft.page_query = draft.search.text.clone();
                        },
                    ),
                );
            }
        }
        panel = panel.child(pages);
    }
    let save_label = if draft.enable {
        "Save and enable"
    } else {
        "Save rules"
    };
    let mirror = row()
        .gap(8.0)
        .center_y()
        .child(toggle_switch(
            "watch-mirror",
            "Mirror subfolders",
            draft.mirror,
            theme,
            |s| {
                let editor = &mut s.auto_import.editor;
                editor.mirror = !editor.mirror;
            },
        ))
        .child(
            text("Mirror subfolders")
                .font(TYPE_META)
                .color(theme.text_primary),
        );
    let actions = row()
        .gap(8.0)
        .flex_wrap()
        .child(
            small_button("watch-save", save_label, &assets::CHECK, theme)
                .on_press(|s: &mut DesktopState| s.save_watch()),
        )
        .child(
            small_button("watch-cancel", "Cancel", &assets::X_MARK, theme)
                .on_press(|s: &mut DesktopState| s.auto_import.editor = Default::default()),
        );
    let hint =
        "Mirror creates subfolders under the destination, or at the library root for Unsorted.";
    panel
        .child(mirror)
        .child(
            text(hint)
                .font(TYPE_MICRO)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        )
        .child(form_field(
            "Default tags, separated by commas",
            "watch-tags",
            "Travel, Photos",
            &draft.tags,
            |s| &mut s.auto_import.editor.tags,
            theme,
        ))
        .children(draft.error.as_ref().map(|error| {
            text(error.clone())
                .font(TYPE_META)
                .color(rgba(248, 113, 113, 1.0))
                .w_full()
                .wrap()
        }))
        .child(actions)
}

/// A labelled single-line text input row bound through `bind`.
pub(crate) fn form_field(
    label: &'static str,
    key: &'static str,
    placeholder: &'static str,
    edit: &TextEdit,
    bind: fn(&mut DesktopState) -> &mut TextEdit,
    theme: &PhoenixTheme,
) -> rune::El {
    col()
        .w_full()
        .gap(5.0)
        .child(field_label(label, theme))
        .child(
            row()
                .w_full()
                .h(32.0)
                .px(10.0)
                .center_y()
                .radius(7.0)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text_input(edit, TYPE_META)
                        .key(key)
                        .label(label)
                        .single_line()
                        .h(24.0)
                        .align_y(rune::Align::Center)
                        .grow(1.0)
                        .min_w(0.0)
                        .fill(rune::Color::TRANSPARENT)
                        .focusable(true)
                        .placeholder(placeholder, theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .on_edit(bind),
                ),
        )
}

pub fn ai_models_tab(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    use crate::ai_settings::AiSection;
    use crate::ai_settings_ui as ai_ui;

    let config = card(theme)
        .key("settings-ai-config")
        .child(card_title("Configuration", theme))
        .child(setting_row(
            "Export / Import",
            "Save the provider list as JSON, or load one. API keys are never exported: they stay in this computer's keychain, and an account may only name the environment variable that holds its key.",
            row()
                .gap(ui::GAP_INLINE)
                .child(
                    small_button("set-ai-export", "Export…", &assets::EXPORT, theme).on_press_tx(
                        |s: &mut DesktopState, tx: &mut Tx| {
                            let json = crate::ai_models::export_config(&s.prefs.ai_models);
                            tx.save_file(
                                rune::FileDialogOptions {
                                    title: "Export AI models config".to_string(),
                                    file_name: Some("suzaku-ai-models.json".to_string()),
                                    ..rune::FileDialogOptions::default()
                                }
                                .filter("JSON", &["json"]),
                                move |s: &mut DesktopState, result, _tx| {
                                    if let Ok(Some(path)) = result {
                                        s.status_toast = Some(match std::fs::write(&path, &json) {
                                            Ok(()) => format!("Exported to {}", path.display()),
                                            Err(e) => format!("Could not write the config: {e}"),
                                        });
                                    }
                                },
                            );
                        },
                    ),
                )
                .child(
                    small_button("set-ai-import", "Import…", &assets::IMPORT, theme).on_press_tx(
                        |_s: &mut DesktopState, tx: &mut Tx| {
                            tx.open_files(
                                rune::FileDialogOptions {
                                    title: "Import AI models config".to_string(),
                                    ..rune::FileDialogOptions::default()
                                }
                                .filter("JSON", &["json"]),
                                |s: &mut DesktopState, result, _tx| {
                                    let Ok(Some(paths)) = result else { return };
                                    let Some(path) = paths.first() else { return };
                                    // Read and validated on a worker thread.
                                    s.start_ai_config_import(path.clone());
                                },
                            );
                        },
                    ),
                ),
            theme,
        ))
        .children(state.ai_form.pending_import.as_ref().map(|pending| {
            col()
                .key("set-ai-import-confirm")
                .w_full()
                .gap(ui::GAP_ROW)
                .child(
                    text(format!(
                        "This config would send API keys from your environment to other hosts: {}. Only apply it if you trust where it came from.",
                        pending.unfamiliar_key_hosts.join(", ")
                    ))
                    .font(TYPE_META)
                    .color(theme.text_secondary)
                    .w_full()
                    .wrap(),
                )
                .child(
                    row()
                        .gap(ui::GAP_INLINE)
                        .child(
                            small_button("set-ai-import-apply", "Apply anyway", &assets::CHECK, theme)
                                .on_press(|s: &mut DesktopState| s.confirm_pending_ai_import()),
                        )
                        .child(
                            small_button("set-ai-import-cancel", "Cancel", &assets::WIN_CLOSE, theme)
                                .on_press(|s: &mut DesktopState| s.cancel_pending_ai_import()),
                        ),
                )
        }));
    let body = tab_body().child(ai_ui::section_switcher(state, theme));
    match state.ai_ui.section {
        AiSection::Providers => body
            .child(ai_ui::providers_card(state, theme))
            .child(ai_ui::form_card(state, theme)),
        AiSection::Tasks => body.child(ai_ui::tasks_card(state, theme)),
        AiSection::Local => body
            .child(crate::siglip2::visual_search_card(state, theme))
            .child(ai_ui::ocr_card(state, theme))
            .child(ai_ui::local_models_card(state, theme)),
        AiSection::Files => ai_ui::files_cards(state, theme)
            .into_iter()
            .fold(body, |body, card| body.child(card)),
        AiSection::Config => body.child(config),
    }
}
