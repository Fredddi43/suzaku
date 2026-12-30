//! The toolbar's own popovers: the search-scope dropdown, the image-search panel and the
//! View & Layout popover, plus the Always on Top pin.
//!
//! One `Option<HeaderMenu>` (`FilterUi::menu`) says which of them is open, so each place that
//! gates on "a popover is open" gains one condition. Every control reuses the setters the old
//! scattered controls used (`choose_sort`, `set_include_subfolders`, `set_show_captions`,
//! `toggle_inspector`, …), so their shortcuts and persistence keep working.

use std::sync::Arc;

use phoenix_core::{SortDir, SortKey};
use rune::{
    Align, Color, Cx, Drag, El, FileDialogOptions, Key, KeyEvent, Phase, ScrollSpec, Side,
    Transition, Tx, col, el, icon, row, text,
};

use crate::assets;
use crate::filter_ui::{CLIPBOARD, IMAGE_SEARCH, PIN_TOP};
use crate::filters::{ScopeField, SearchScope};
use crate::image_search::ImageSource;
use crate::state::{ActiveView, DesktopState, LayoutMode};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_CONTROL, TYPE_CONTROL_MEDIUM, TYPE_META, TYPE_MICRO,
    TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD, TYPE_MICRO_TABULAR, rgba,
};
use crate::view_options::{InfoField, ThumbnailMode};

/// Which toolbar popover is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderMenu {
    /// The search-scope checklist under the search box.
    Scope,
    /// Pick, drop or paste an image to search by.
    ImageSearch,
    /// Layout, thumbnails, sort and what each tile shows.
    View,
}

impl DesktopState {
    /// Opens `menu` (closing the other toolbar popovers), or closes it when it is already open.
    pub fn toggle_header_menu(&mut self, menu: HeaderMenu) {
        if self.filter_ui.menu == Some(menu) {
            self.filter_ui.menu = None;
            return;
        }
        self.filter_ui.menu = Some(menu);
        self.filter_popover_open = false;
        self.crumb_popover_open = false;
        self.search_autocomplete_open = false;
        self.plugin_toolbar_menu_open = false;
        if menu == HeaderMenu::ImageSearch {
            self.filter_ui.image_note = None;
        }
    }

    pub fn close_header_menu(&mut self) {
        self.filter_ui.menu = None;
    }

    /// Replaces the search scope, persists it and re-runs a non-empty search under it.
    pub fn set_search_scope(&mut self, scope: SearchScope) {
        if self.extra.scope == scope {
            return;
        }
        let visual_changed = self.extra.scope.visual_meaning != scope.visual_meaning;
        self.extra.scope = scope;
        self.prefs.search_scope = scope;
        self.save_prefs();
        if visual_changed {
            self.trigger_semantic_search();
        }
        if !self.search_query.trim().is_empty() {
            self.refresh_live_query();
        }
    }

    /// Flips one scope field (the last checked one stays on).
    pub fn toggle_scope_field(&mut self, field: ScopeField) {
        let mut scope = self.extra.scope;
        scope.toggle(field);
        self.set_search_scope(scope);
    }

    /// Toggles natural-language `Visual meaning` (on-device SigLIP2) search mode.
    pub fn toggle_visual_meaning(&mut self) {
        let mut scope = self.extra.scope;
        scope.visual_meaning = !scope.visual_meaning;
        self.set_search_scope(scope);
    }

    /// Edits one view option, persists it and repaints.
    pub fn edit_view_options(&mut self, edit: impl FnOnce(&mut crate::view_options::ViewOptions)) {
        let before = self.prefs.view;
        edit(&mut self.prefs.view);
        if self.prefs.view != before {
            self.save_prefs();
        }
    }

    /// Starts an image search from a clipboard read: an image first, then a copied image file.
    pub fn image_search_from_clipboard(&mut self, content: &rune::ClipboardContent) {
        if let Some(image) = content.image() {
            self.start_image_search(ImageSource::Png(Arc::<[u8]>::from(image.png())));
        } else if let Some(path) = content.files().iter().find(|p| is_image_path(p)) {
            self.start_image_search(ImageSource::File(path.clone()));
        } else {
            self.filter_ui.image_note = Some("The clipboard holds no image".to_string());
        }
    }
}

/// Whether `path` looks like an image file the decoder may read.
pub fn is_image_path(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        phoenix_core::ingest::is_raw_ext(e)
            || matches!(
                e.to_ascii_lowercase().as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "webp"
                    | "gif"
                    | "bmp"
                    | "tif"
                    | "tiff"
                    | "avif"
                    | "heic"
                    | "heif"
                    | "ico"
            )
    })
}

// ── Chrome ──────────────────────────────────────────────────────────────────────────────

fn shadow_color(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(0, 0, 0, 0.30)
    } else {
        rgba(15, 23, 42, 0.12)
    }
}

/// The glass panel shared by the toolbar popovers, anchored under `anchor`.
fn menu_panel(
    key: &'static str,
    width: f32,
    anchor: &'static str,
    align: Align,
    theme: &PhoenixTheme,
) -> El {
    col()
        .key(key)
        .w(width)
        .padding(10.0)
        .gap(ui::GAP_ROW)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_PANEL)
        .fill(theme.menu_surface())
        .backdrop_blur(22.0)
        .border_gradient(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(0, 0, 0, 0.08)
            },
            theme.border,
        )
        .shadow(12.0, 32.0, shadow_color(theme))
        .anchored_fit(anchor, Side::Bottom, align, 6.0)
        .modal(true, |s: &mut DesktopState| s.close_header_menu())
        .on_escape(|s: &mut DesktopState, _tx| s.close_header_menu())
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
}

fn title(label: &str, theme: &PhoenixTheme) -> El {
    text(label.to_string())
        .font(TYPE_BODY_MEDIUM)
        .color(theme.text_primary)
}

fn section(label: &str, theme: &PhoenixTheme) -> El {
    text(label.to_string())
        .font(TYPE_MICRO_SEMIBOLD)
        .color(theme.text_tertiary)
}

fn divider(theme: &PhoenixTheme) -> El {
    el().w_full().h(1.0).fill(theme.border)
}

/// A full-width checkbox / switch row.
fn check_row(key: String, label: &str, on: bool, role: &'static str, theme: &PhoenixTheme) -> El {
    row()
        .key(key)
        .w_full()
        .h(28.0)
        .px(8.0)
        .gap(ui::GAP_ROW)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center_y()
        .role(role)
        .label(label.to_string())
        .focusable(true)
        .checked(on)
        .press_scale(0.98)
        .fill(Color::TRANSPARENT)
        .hover_fill(theme.hover)
        .focus_ring(2.0, 1.0, theme.selection)
        .child(
            el().size(16.0, 16.0)
                .radius(4.0)
                .center()
                .fill(if on {
                    theme.accent_fill
                } else {
                    Color::TRANSPARENT
                })
                .border(
                    1.5,
                    if on {
                        theme.accent
                    } else {
                        theme.border_strong
                    },
                )
                .child(if on {
                    icon(&assets::CHECK, 11.0).color(theme.on_accent)
                } else {
                    el().size(11.0, 11.0)
                }),
        )
        .child(
            text(label.to_string())
                .font(TYPE_CONTROL)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
}

fn small_button(key: &'static str, label: &str, theme: &PhoenixTheme, primary: bool) -> El {
    small_button_with_icon(key, label, None, theme, primary)
}

/// [`small_button`] with a leading icon: icon first, a 6 pt gap, then the label — the order and
/// spacing of every other icon button in the app.
fn small_button_with_icon(
    key: &'static str,
    label: &str,
    glyph: Option<&'static rune::Icon>,
    theme: &PhoenixTheme,
    primary: bool,
) -> El {
    el().key(key)
        .h(28.0)
        .px(12.0)
        .gap(ui::GAP_INLINE)
        .center()
        .role("button")
        .label(label.to_string())
        .focusable(true)
        .radius(ui::RADIUS_SMALL)
        .fill(if primary {
            theme.accent_fill
        } else {
            theme.ctl
        })
        .hover_fill(if primary {
            theme.accent
        } else {
            theme.ctl_strong
        })
        .border(
            1.0,
            if primary {
                Color::TRANSPARENT
            } else {
                theme.border
            },
        )
        .press_scale(0.97)
        .focus_ring(2.0, 1.0, theme.selection)
        .children(glyph.map(|glyph| {
            icon(glyph, 13.0)
                .key(format!("{key}-icon"))
                .color(if primary {
                    theme.on_accent
                } else {
                    theme.text_secondary
                })
        }))
        .child(
            text(label.to_string())
                .font(TYPE_CONTROL_MEDIUM)
                .color(if primary {
                    theme.on_accent
                } else {
                    theme.text_primary
                }),
        )
}

// ── Search scope ────────────────────────────────────────────────────────────────────────

/// The small caret button inside the search box that opens the scope checklist. `compact` drops
/// the caret (a field too narrow for it): the magnifier alone opens the checklist.
pub fn scope_button(state: &DesktopState, theme: &PhoenixTheme, compact: bool) -> El {
    let open = state.filter_ui.menu == Some(HeaderMenu::Scope);
    let custom = !state.extra.scope.is_default();
    let label = format!("Search in: {}", state.extra.scope.summary());
    let button = el()
        .key("header-search-scope")
        .h(20.0)
        .px(3.0)
        .gap(1.0)
        .radius(5.0)
        .center()
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .checked(open)
        .press_scale(0.94)
        .fill(if open {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(theme.hover)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(|s: &mut DesktopState| s.toggle_header_menu(HeaderMenu::Scope))
        .child(icon(&assets::SEARCH, 15.0).color(if open || custom {
            theme.accent
        } else {
            theme.text_tertiary
        }));
    if compact {
        button
    } else {
        button.child(icon(&assets::CARET_DOWN, 9.0).color(theme.text_tertiary))
    }
}

/// The scope checklist: which fields the search text is matched against, plus the on-device
/// `Visual meaning` semantic search mode toggle.
pub fn scope_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let scope = state.extra.scope;
    let mut panel = menu_panel(
        "search-scope-menu",
        248.0,
        "header-search",
        Align::Start,
        theme,
    )
    .child(title("Search mode", theme))
    .child(
        check_row(
            "scope-visual-meaning".to_string(),
            "Visual meaning",
            scope.visual_meaning,
            "checkbox",
            theme,
        )
        .on_press(|s: &mut DesktopState| s.toggle_visual_meaning()),
    );
    if scope.visual_meaning && !state.siglip2_ready() {
        panel = panel.child(
            col()
                .w_full()
                .gap(4.0)
                .px(6.0)
                .py(4.0)
                .radius(6.0)
                .fill(theme.ctl)
                .child(
                    text("Requires the on-device SigLIP2 model.")
                        .font(TYPE_MICRO)
                        .color(theme.text_secondary)
                        .w_full()
                        .wrap(),
                )
                .child(
                    small_button("scope-visual-setup", "Set up in AI Settings", theme, false)
                        .on_press(|s: &mut DesktopState| {
                            s.close_header_menu();
                            s.open_siglip2_settings();
                        }),
                ),
        );
    }
    panel = panel.child(divider(theme)).child(title("Search in", theme));
    for field in ScopeField::ALL {
        let on = scope.get(field);
        panel = panel.child(
            check_row(
                format!("scope-{}", field.key()),
                field.label(),
                on,
                "checkbox",
                theme,
            )
            .on_press(move |s: &mut DesktopState| s.toggle_scope_field(field)),
        );
    }
    panel
        .child(divider(theme))
        .child(
            text("Enter at least 3 characters to search notes and URLs.")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .gap(ui::GAP_INLINE)
                .child(
                    small_button("scope-all", "Select all", theme, false).on_press(
                        |s: &mut DesktopState| {
                            s.set_search_scope(SearchScope {
                                name: true,
                                folder_name: true,
                                folder_description: true,
                                extension: true,
                                tags: true,
                                url: true,
                                notes: true,
                                ocr_text: true,
                                visual_meaning: s.extra.scope.visual_meaning,
                            })
                        },
                    ),
                )
                .child(
                    small_button("scope-reset", "Reset", theme, false).on_press(
                        |s: &mut DesktopState| s.set_search_scope(SearchScope::default()),
                    ),
                ),
        )
}

// ── Image search ────────────────────────────────────────────────────────────────────────

/// The image-search button inside the search box.
pub fn image_search_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let open = state.filter_ui.menu == Some(HeaderMenu::ImageSearch);
    let active = state.image_search_active() || state.filter_ui.image_busy;
    el().key("header-image-search")
        .size(20.0, 20.0)
        .radius(5.0)
        .center()
        .role("button")
        .label("Search by image")
        .help("Search by image")
        .focusable(true)
        .checked(open || active)
        .press_scale(0.94)
        .fill(if open {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(theme.hover)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(|s: &mut DesktopState| s.toggle_header_menu(HeaderMenu::ImageSearch))
        .child(icon(&IMAGE_SEARCH, 15.0).color(if open || active {
            theme.accent
        } else {
            theme.text_tertiary
        }))
}

fn pick_image_file(state: &mut DesktopState, tx: &mut Tx) {
    if state.live_library.is_none() {
        state.filter_ui.image_note = Some("Open a Suzaku library to search by image".to_string());
        return;
    }
    let options = FileDialogOptions {
        title: "Choose an image to search by".to_string(),
        filters: vec![(
            "Images".to_string(),
            [
                "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "avif", "heic", "heif",
                "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "pef", "raf", "srw",
            ]
            .iter()
            .map(|e| (*e).to_string())
            .collect(),
        )],
        ..FileDialogOptions::default()
    };
    tx.open_files(options, |s: &mut DesktopState, result, _tx| {
        if let Ok(Some(paths)) = result
            && let Some(first) = paths.into_iter().next()
        {
            s.start_image_search(ImageSource::File(first));
        }
    });
}

/// The image-search panel: choose a file, drop one on it, or paste from the clipboard.
pub fn image_search_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let ui = &state.filter_ui;
    let dropping = state.drop_hover;
    let zone = col()
        .key("image-search-drop")
        .w_full()
        .h(96.0)
        .gap(4.0)
        .center()
        .radius(10.0)
        .continuous_corners()
        .fill(if dropping {
            theme.accent.alpha(0.14)
        } else {
            theme.sidebar
        })
        .border(
            1.5,
            if dropping {
                theme.accent
            } else {
                theme.border_strong
            },
        )
        .child(icon(&IMAGE_SEARCH, 24.0).color(theme.text_secondary))
        .child(
            text("Drop an image here")
                .font(TYPE_CONTROL_MEDIUM)
                .color(theme.text_primary),
        )
        .child(
            text("or paste one with Ctrl+V")
                .font(TYPE_META)
                .color(theme.text_tertiary),
        )
        .on_drop_files(|s: &mut DesktopState, files, _tx| {
            s.drop_hover = false;
            if let Some(path) = files.iter().find(|p| is_image_path(p)) {
                s.start_image_search(ImageSource::File(path.clone()));
            } else {
                s.filter_ui.image_note = Some("That is not an image file".to_string());
            }
        })
        .on_drop_hover(|s: &mut DesktopState, over, _tx| s.drop_hover = over);
    let mut panel = menu_panel(
        "image-search-menu",
        300.0,
        // The search field itself, which is always on screen: its image button only exists when
        // the field is wide enough, and an anchor that is not drawn would show no panel at all.
        "header-search",
        Align::End,
        theme,
    )
    .child(title("Search by image", theme))
    .child(zone)
    .child(
        row()
            .w_full()
            .gap(ui::GAP_INLINE)
            .child(
                small_button("image-search-choose", "Choose file…", theme, true)
                    .grow(1.0)
                    .on_press_tx(|s: &mut DesktopState, tx: &mut Tx| pick_image_file(s, tx)),
            )
            .child(
                small_button_with_icon(
                    "image-search-paste",
                    "Paste",
                    Some(&CLIPBOARD),
                    theme,
                    false,
                )
                .on_press_tx(|_s: &mut DesktopState, tx: &mut Tx| {
                    tx.read_clipboard(|s: &mut DesktopState, content, _tx| {
                        s.image_search_from_clipboard(content);
                    });
                }),
            ),
    );
    if let Some(id) = state.selected_item {
        panel = panel.child(
            small_button(
                "image-search-selected",
                "Find similar to the selected item",
                theme,
                false,
            )
            .on_press(move |s: &mut DesktopState| s.start_image_search(ImageSource::Item(id))),
        );
    }
    if ui.image_busy {
        panel = panel.child(
            text("Comparing against the library…")
                .key("image-search-status")
                .font(TYPE_META)
                .color(theme.text_secondary),
        );
    }
    if let Some(note) = &ui.image_note {
        panel = panel.child(
            text(note.clone())
                .key("image-search-note")
                .font(TYPE_META)
                .color(theme.destructive)
                .w_full()
                .wrap(),
        );
    }
    if let Some(sim) = &state.extra.similar {
        panel = panel
            .child(divider(theme))
            .child(
                text(format!(
                    "Showing {} items similar to {}",
                    sim.ids.len(),
                    sim.label
                ))
                .key("image-search-result")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
            )
            .child(
                small_button("image-search-clear", "Clear image search", theme, false).on_press(
                    |s: &mut DesktopState| {
                        s.clear_image_search();
                        s.close_header_menu();
                    },
                ),
            );
    }
    panel.child(
        text("Matches preview colors, layout and shape.")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary)
            .w_full()
            .wrap(),
    )
}

// ── View & Layout ───────────────────────────────────────────────────────────────────────

/// The single toolbar button that opens the View & Layout popover.
pub fn view_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let open = state.filter_ui.menu == Some(HeaderMenu::View);
    let glyph = match state.layout_mode {
        LayoutMode::Grid => &assets::GRID_LAYOUT,
        LayoutMode::Masonry => &assets::MASONRY_LAYOUT,
        LayoutMode::List => &assets::LIST_LAYOUT,
        LayoutMode::Justified => &assets::JUSTIFIED_VIEW,
    };
    el().key("header-view")
        .h(30.0)
        .px(8.0)
        .gap(5.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center()
        .role("button")
        .label("View and layout")
        .help("View and layout")
        .focusable(true)
        .checked(open)
        .press_scale(0.96)
        .fill(if open { theme.selrow } else { theme.ctl })
        .hover_fill(theme.ctl_strong)
        .border(
            1.0,
            if open {
                theme.accent.alpha(0.45)
            } else {
                Color::TRANSPARENT
            },
        )
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(|s: &mut DesktopState| s.toggle_header_menu(HeaderMenu::View))
        .child(icon(glyph, ui::ICON_TOOL).color(if open {
            theme.accent
        } else {
            theme.text_secondary
        }))
        .child(icon(&assets::CARET_DOWN, 10.0).color(theme.text_tertiary))
}

fn segment(key: &'static str, label: &'static str, on: bool, theme: &PhoenixTheme) -> El {
    el().key(key)
        .grow(1.0)
        .h(26.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("radio")
        .label(label)
        .focusable(true)
        .checked(on)
        .press_scale(0.97)
        .fill(if on {
            theme.accent.alpha(0.20)
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if on {
                theme.accent.alpha(0.55)
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(if on {
            theme.accent.alpha(0.20)
        } else {
            theme.hover
        })
        .focus_ring(2.0, 1.0, theme.selection)
}

/// Layout, thumbnails, sort and the per-tile display options, edited in place.
pub fn view_popover(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    let (_, window_h) = cx.window_size();
    let view = state.prefs.view;
    let in_folder = state.active_view == ActiveView::SetDetail && state.active_folder.is_some();
    let item_grid = !matches!(
        state.active_view,
        ActiveView::SetsGrid | ActiveView::Duplicates | ActiveView::Board
    );

    // Layout.
    let layouts: [(&str, &rune::Icon, &str, LayoutMode); 4] = [
        (
            "layout-justified",
            &assets::JUSTIFIED_VIEW,
            state.tr("layout.justified"),
            LayoutMode::Justified,
        ),
        (
            "layout-grid",
            &assets::GRID_LAYOUT,
            state.tr("layout.grid"),
            LayoutMode::Grid,
        ),
        (
            "layout-masonry",
            &assets::MASONRY_LAYOUT,
            "Masonry",
            LayoutMode::Masonry,
        ),
        (
            "layout-list",
            &assets::LIST_LAYOUT,
            state.tr("layout.list"),
            LayoutMode::List,
        ),
    ];
    let mut layout_row = row()
        .key("view-layouts")
        .w_full()
        .gap(3.0)
        .padding(2.0)
        .radius(9.0)
        .fill(theme.ctl);
    for (key, glyph, label, mode) in layouts {
        let on = state.layout_mode == mode;
        layout_row = layout_row.child(
            segment(key, label, on, theme)
                .gap(5.0)
                .child(icon(glyph, 15.0).color(if on {
                    theme.accent
                } else {
                    theme.text_secondary
                }))
                .child(text(label).font(TYPE_MICRO_CONTROL).color(if on {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }))
                .on_press(move |s: &mut DesktopState| s.layout_mode = mode),
        );
    }

    // Thumbnails: Speed | Quality.
    let thumbs = row()
        .key("view-thumbs")
        .w_full()
        .gap(3.0)
        .padding(2.0)
        .radius(9.0)
        .fill(theme.ctl)
        .child(
            segment(
                "view-thumbs-speed",
                state.tr("layout.speed"),
                view.thumbnails == ThumbnailMode::Speed,
                theme,
            )
            .child(
                text(state.tr("layout.speed"))
                    .font(TYPE_MICRO_CONTROL)
                    .color(theme.text_primary),
            )
            .on_press(|s: &mut DesktopState| {
                s.edit_view_options(|v| v.thumbnails = ThumbnailMode::Speed)
            }),
        )
        .child(
            segment(
                "view-thumbs-quality",
                state.tr("layout.quality"),
                view.thumbnails == ThumbnailMode::Quality,
                theme,
            )
            .child(
                text(state.tr("layout.quality"))
                    .font(TYPE_MICRO_CONTROL)
                    .color(theme.text_primary),
            )
            .on_press(|s: &mut DesktopState| {
                s.edit_view_options(|v| v.thumbnails = ThumbnailMode::Quality)
            }),
        );

    // Sort.
    let sorts: [(&str, &str, SortKey, SortDir); 6] = [
        (
            "sort-opt-created",
            "Date added",
            SortKey::CreatedAt,
            SortDir::Desc,
        ),
        (
            "sort-opt-modified",
            "Date modified",
            SortKey::ModifiedAt,
            SortDir::Desc,
        ),
        ("sort-opt-name", "File name", SortKey::Name, SortDir::Asc),
        ("sort-opt-rating", "Rating", SortKey::Rating, SortDir::Desc),
        (
            "sort-opt-size",
            "File size",
            SortKey::SizeBytes,
            SortDir::Desc,
        ),
        (
            "sort-opt-random",
            "Random",
            SortKey::Random(42),
            SortDir::Desc,
        ),
    ];
    let mut sort_row = row().key("view-sorts").w_full().flex_wrap().gap(4.0);
    for (key, label, sort_key, default_dir) in sorts {
        let on = std::mem::discriminant(&state.sort_key) == std::mem::discriminant(&sort_key);
        sort_row = sort_row.child(
            el().key(key)
                .h(24.0)
                .px(9.0)
                .center()
                .radius(ui::RADIUS_PANEL)
                .role("radio")
                .label(label)
                .focusable(true)
                .checked(on)
                .press_scale(0.97)
                .fill(if on {
                    theme.accent.alpha(0.16)
                } else {
                    theme.ctl
                })
                .border(
                    1.0,
                    if on {
                        theme.accent.alpha(0.45)
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .hover_fill(if on {
                    theme.accent.alpha(0.16)
                } else {
                    theme.ctl_strong
                })
                .focus_ring(2.0, 1.0, theme.selection)
                .child(text(label).font(TYPE_MICRO_CONTROL).color(if on {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }))
                .on_press(move |s: &mut DesktopState| s.choose_sort(sort_key, default_dir)),
        );
    }
    let asc = state.sort_dir == SortDir::Asc;
    let direction = row()
        .key("view-sort-dir")
        .w_full()
        .gap(3.0)
        .padding(2.0)
        .radius(9.0)
        .fill(theme.ctl)
        .child(
            segment("sort-dir-desc", state.tr("sort.descending"), !asc, theme)
                .gap(5.0)
                .child(icon(&assets::SORT_DESC, ui::ICON_INLINE).color(if !asc {
                    theme.accent
                } else {
                    theme.text_secondary
                }))
                .child(
                    text(state.tr("sort.descending"))
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_primary),
                )
                .on_press(|s: &mut DesktopState| set_sort_dir(s, SortDir::Desc)),
        )
        .child(
            segment("sort-dir-asc", state.tr("sort.ascending"), asc, theme)
                .gap(5.0)
                .child(icon(&assets::SORT_ASC, ui::ICON_INLINE).color(if asc {
                    theme.accent
                } else {
                    theme.text_secondary
                }))
                .child(
                    text(state.tr("sort.ascending"))
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_primary),
                )
                .on_press(|s: &mut DesktopState| set_sort_dir(s, SortDir::Asc)),
        );

    // What each tile shows.
    let mut show = col().key("view-show").w_full().gap(1.0);
    show = show.child(
        check_row(
            "view-show-name".into(),
            state.tr("inspector.name"),
            state.show_captions,
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let next = !s.show_captions;
            s.set_show_captions(next);
        }),
    );
    show = show.child(
        check_row(
            "view-show-info".into(),
            "Item info",
            view.show_item_info,
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            s.edit_view_options(|v| v.show_item_info = !v.show_item_info)
        }),
    );
    if view.show_item_info {
        let mut fields = row()
            .key("view-info-fields")
            .w_full()
            .flex_wrap()
            .gap(4.0)
            .pl(32.0)
            .pb(2.0);
        for field in crate::view_options::InfoFields::ALL {
            let on = view.info.get(field);
            fields = fields.child(info_pill(field, on, theme));
        }
        show = show.child(fields);
    }
    show = show
        .child(
            check_row(
                "view-show-extension".into(),
                "Extension in the name",
                view.show_extension,
                "switch",
                theme,
            )
            .on_press(|s: &mut DesktopState| {
                s.edit_view_options(|v| v.show_extension = !v.show_extension)
            }),
        )
        .child(
            check_row(
                "view-show-ext-label".into(),
                "Extension label",
                view.show_extension_label,
                "switch",
                theme,
            )
            .on_press(|s: &mut DesktopState| {
                s.edit_view_options(|v| v.show_extension_label = !v.show_extension_label)
            }),
        )
        .child(
            check_row(
                "view-show-annotation".into(),
                "Annotation",
                view.show_annotation,
                "switch",
                theme,
            )
            .on_press(|s: &mut DesktopState| {
                s.edit_view_options(|v| v.show_annotation = !v.show_annotation)
            }),
        );
    if in_folder {
        show = show.child(
            check_row(
                "view-show-subfolders".into(),
                "Include subfolder items",
                state.include_subfolders,
                "switch",
                theme,
            )
            .on_press(|s: &mut DesktopState| {
                let next = !s.include_subfolders;
                s.set_include_subfolders(next);
            }),
        );
    }

    // Panels and refresh.
    let panels = col()
        .key("view-panels")
        .w_full()
        .gap(1.0)
        .child(
            check_row(
                "view-show-sidebar".into(),
                "Sidebar",
                !state.sidebar_collapsed,
                "switch",
                theme,
            )
            .on_press(|s: &mut DesktopState| s.sidebar_collapsed = !s.sidebar_collapsed),
        )
        .child(
            check_row(
                "view-show-inspector".into(),
                "Inspector",
                state.inspector_open,
                "switch",
                theme,
            )
            .on_press(|s: &mut DesktopState| s.toggle_inspector()),
        );

    let max_h = (window_h - 90.0).max(240.0);
    let mut panel = menu_panel("view-menu", 352.0, "header-view", Align::End, theme)
        .max_h(max_h)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(14.0)
        .child(title("View & Layout", theme));
    if item_grid {
        panel = panel
            .child(section("Layout", theme))
            .child(layout_row)
            .child(section("Thumbnails", theme))
            .child(thumbs);
    }
    panel = panel
        .child(section("Sort by", theme))
        .child(sort_row)
        .child(direction);
    if item_grid {
        panel = panel
            .child(divider(theme))
            .child(section("Show", theme))
            .child(show);
    }
    panel
        .child(divider(theme))
        .child(section("Panels", theme))
        .child(panels)
        .child(divider(theme))
        .child(
            small_button_with_icon(
                "view-refresh",
                "Refresh",
                Some(&assets::REFRESH),
                theme,
                false,
            )
            .on_press(|s: &mut DesktopState| {
                s.last_query = None;
                s.refresh_live_query();
                s.close_header_menu();
            }),
        )
}

fn set_sort_dir(state: &mut DesktopState, dir: SortDir) {
    state.sort_dir = dir;
    state.remember_folder_sort();
    state.refresh_live_query();
}

fn info_pill(field: InfoField, on: bool, theme: &PhoenixTheme) -> El {
    let label = field.label();
    el().key(format!("view-info-{}", field.key()))
        .h(22.0)
        .px(8.0)
        .center()
        .radius(11.0)
        .role("checkbox")
        .label(label)
        .focusable(true)
        .checked(on)
        .press_scale(0.97)
        .fill(if on {
            theme.accent.alpha(0.16)
        } else {
            theme.ctl
        })
        .border(
            1.0,
            if on {
                theme.accent.alpha(0.40)
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(if on {
            theme.accent.alpha(0.16)
        } else {
            theme.ctl_strong
        })
        .focus_ring(2.0, 1.0, theme.selection)
        .child(text(label).font(TYPE_MICRO_CONTROL).color(if on {
            theme.text_primary
        } else {
            theme.text_secondary
        }))
        .on_press(move |s: &mut DesktopState| s.edit_view_options(|v| v.info.toggle(field)))
}

// ── Always on top ───────────────────────────────────────────────────────────────────────

/// The pin in the title bar: keeps the window above every other window while on.
pub fn always_on_top_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let on = state.prefs.always_on_top;
    let label = if on {
        "Always on top: on"
    } else {
        "Always on top"
    };
    el().key("header-always-on-top")
        .size(30.0, 30.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center()
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .checked(on)
        .press_scale(0.96)
        .fill(if on {
            theme.accent.alpha(0.18)
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if on {
                theme.accent.alpha(0.50)
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(if on {
            theme.accent.alpha(0.26)
        } else {
            theme.hover
        })
        .press_fill(theme.ctl_strong)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(|s: &mut DesktopState| {
            let next = !s.prefs.always_on_top;
            s.set_always_on_top(next);
        })
        .child(icon(&PIN_TOP, ui::ICON_TOOL).color(if on {
            theme.accent
        } else {
            theme.text_secondary
        }))
}

const OPACITY_TRACK_W: f32 = 54.0;
const OPACITY_THUMB: f32 = 11.0;
const OPACITY_THUMB_OFFSET: f32 = -4.0;

fn opacity_fraction(opacity: f32) -> f32 {
    let clamped = crate::window_pin::clamp_opacity(opacity);
    let span = crate::window_pin::MAX_OPACITY - crate::window_pin::MIN_OPACITY;
    ((clamped - crate::window_pin::MIN_OPACITY) / span).clamp(0.0, 1.0)
}

fn opacity_at(x: f32, w: f32) -> f32 {
    let t = if w <= 0.0 {
        1.0
    } else {
        (x / w).clamp(0.0, 1.0)
    };
    let raw = crate::window_pin::MIN_OPACITY
        + t * (crate::window_pin::MAX_OPACITY - crate::window_pin::MIN_OPACITY);
    (raw * 100.0).round() / 100.0
}

fn step_opacity_cycle(state: &mut DesktopState) {
    if state.prefs.window_opacity >= crate::window_pin::MAX_OPACITY - 0.005 {
        state.set_window_opacity(crate::window_pin::MIN_OPACITY);
    } else {
        state.step_window_opacity(crate::window_pin::OPACITY_STEP);
    }
}

/// Compact window opacity slider (`20%..100%`) placed beside the moodboard's Always on Top pin.
/// Follows the header column-count slider's drag and keyboard pattern. Mutes to `100%` and
/// disables interaction when the active windowing system (e.g. Wayland) ignores client opacity.
pub fn window_opacity_slider(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let supported = crate::window_pin::overlay_supported();
    let opacity = crate::window_pin::effective_opacity(state.prefs.window_opacity);
    let pct = (opacity * 100.0).round() as u32;
    let value = opacity_fraction(opacity);
    let filled = OPACITY_TRACK_W * value;
    let thumb_x = (filled - OPACITY_THUMB / 2.0).clamp(0.0, OPACITY_TRACK_W - OPACITY_THUMB);
    let thumb_fill = if !supported {
        theme.ctl_strong
    } else if theme.dark {
        rgba(255, 255, 255, 0.92)
    } else {
        rgba(255, 255, 255, 1.0)
    };
    let thumb_border = if theme.dark {
        rgba(0, 0, 0, 0.25)
    } else {
        rgba(0, 0, 0, 0.16)
    };
    let thumb_shadow = if theme.dark {
        rgba(0, 0, 0, 0.45)
    } else {
        rgba(15, 23, 42, 0.18)
    };

    let rail = el()
        .key("board-tool-window-opacity-rail")
        .h(26.0)
        .w(OPACITY_TRACK_W)
        .center_y()
        .role("button")
        .label(if supported {
            format!("Window opacity: {pct}%")
        } else {
            "Window opacity: unsupported on Wayland".to_string()
        })
        .disabled(!supported)
        .opacity(if supported { 1.0 } else { 0.45 })
        .focusable(supported)
        .focus_ring(2.0, 1.0, theme.selection)
        .help(if supported {
            "Drag to adjust window opacity (20%–100%)"
        } else {
            "Window opacity is not supported on Wayland"
        })
        .child(
            el().key("board-tool-window-opacity-track")
                .w(OPACITY_TRACK_W)
                .h(3.0)
                .radius(1.5)
                .fill(theme.ctl_strong)
                .child(
                    el().key("board-tool-window-opacity-fill")
                        .absolute(0.0, 0.0)
                        .w(filled)
                        .h(3.0)
                        .radius(1.5)
                        .fill(if supported {
                            theme.accent
                        } else {
                            theme.text_tertiary
                        }),
                )
                .child(
                    el().key("board-tool-window-opacity-thumb")
                        .pin(Some(thumb_x), Some(OPACITY_THUMB_OFFSET), None, None)
                        .size(OPACITY_THUMB, OPACITY_THUMB)
                        .radius(OPACITY_THUMB / 2.0)
                        .fill(thumb_fill)
                        .border(1.0, thumb_border)
                        .shadow(0.0, 2.0, thumb_shadow),
                ),
        );

    let rail = if supported {
        rail.on_key(|s: &mut DesktopState, event: &KeyEvent, _tx: &mut Tx| {
            match &event.key {
                Key::Enter => step_opacity_cycle(s),
                Key::Text(t) if t == " " => step_opacity_cycle(s),
                Key::Left => {
                    s.step_window_opacity(-crate::window_pin::OPACITY_STEP);
                }
                Key::Right => {
                    s.step_window_opacity(crate::window_pin::OPACITY_STEP);
                }
                _ => return false,
            }
            true
        })
        .on_drag(|s: &mut DesktopState, drag: &mut Drag, _tx: &mut Tx| {
            if drag.cancelled() {
                if s.opacity_slider_dirty {
                    s.opacity_slider_dirty = false;
                    s.save_prefs();
                }
                return;
            }
            let next = opacity_at(drag.x, drag.w);
            match drag.phase {
                Phase::Down | Phase::Move => {
                    s.preview_window_opacity(next);
                }
                Phase::Up => {
                    s.preview_window_opacity(next);
                    if s.opacity_slider_dirty {
                        s.opacity_slider_dirty = false;
                        s.save_prefs();
                    }
                }
            }
        })
    } else {
        rail
    };

    row()
        .key("board-tool-window-opacity")
        .h(26.0)
        .px(6.0)
        .gap(6.0)
        .center_y()
        .no_window_drag()
        .child(rail)
        .child(
            el().key("board-tool-window-opacity-label")
                .min_w(30.0)
                .center()
                .child(
                    text(format!("{pct}%"))
                        .font(TYPE_MICRO_TABULAR)
                        .color(if supported {
                            theme.text_secondary
                        } else {
                            theme.text_tertiary
                        }),
                ),
        )
}

/// Click-through overlay toggle placed beside the moodboard's Always on Top pin.
pub fn click_through_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let supported = crate::window_pin::overlay_supported();
    let on = state.click_through;
    let enabled = on || (supported && !state.viewer_fullscreen);
    let label = if !supported && !on {
        "Click-Through Overlay: Unsupported"
    } else if on {
        "Click-Through Overlay: On"
    } else {
        "Click-Through Overlay"
    };
    let help = if !supported && !on {
        "Click-Through Overlay is not supported on Wayland"
    } else if state.viewer_fullscreen && !on {
        "Exit full screen to enable Click-Through Overlay"
    } else if on {
        "Click-Through Overlay: On (click the system tray icon to exit)"
    } else {
        "Click-Through Overlay (let mouse clicks pass through)"
    };
    let btn = el()
        .key("board-tool-click-through")
        .size(28.0, 26.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center()
        .role("button")
        .label(label)
        .help(help)
        .disabled(!enabled)
        .opacity(if enabled { 1.0 } else { 0.35 })
        .focusable(enabled)
        .checked(on)
        .press_scale(0.96)
        .fill(if on {
            theme.accent.alpha(0.20)
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if on {
                theme.accent.alpha(0.50)
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(if !enabled {
            Color::TRANSPARENT
        } else if on {
            theme.accent.alpha(0.28)
        } else {
            theme.hover
        })
        .press_fill(if enabled {
            theme.ctl_strong
        } else {
            Color::TRANSPARENT
        })
        .focus_ring(2.0, 1.0, theme.selection)
        .child(icon(&assets::CURSOR_ARROW, 14.0).color(if !enabled {
            theme.text_tertiary
        } else if on {
            theme.accent
        } else {
            theme.text_secondary
        }));
    if enabled {
        btn.on_press(|s: &mut DesktopState| {
            let next = !s.click_through;
            s.set_click_through(next);
        })
    } else {
        btn
    }
}

impl DesktopState {
    /// Turns Always on Top on or off: remembers it and asks the window (once it exists; a
    /// window created later picks the saved choice up in `crate::window_pin`). Turning Always on
    /// Top off also disables transient click-through mode so pointer input cannot be trapped.
    pub fn set_always_on_top(&mut self, on: bool) {
        if !on
            && (self.click_through || crate::window_pin::is_click_through())
            && !self.set_click_through(false)
        {
            return;
        }
        self.prefs.always_on_top = on;
        self.save_prefs();
        crate::window_pin::apply(on);
        self.status_toast = Some(if on {
            "Window stays on top".to_string()
        } else {
            "Window no longer stays on top".to_string()
        });
    }

    /// Updates main-window opacity live during a slider drag without writing `desktop_settings.json`
    /// on every mouse move. Skips unchanged values and marks `opacity_slider_dirty` so `Phase::Up`
    /// persists once.
    pub fn preview_window_opacity(&mut self, opacity: f32) -> bool {
        let clamped = crate::window_pin::clamp_opacity(opacity);
        if (self.prefs.window_opacity - clamped).abs() < 1e-4 {
            return true;
        }
        match crate::window_pin::apply_opacity(clamped) {
            crate::window_pin::OverlayApplyResult::Applied
            | crate::window_pin::OverlayApplyResult::PendingWindow => {
                self.prefs.window_opacity = clamped;
                self.opacity_slider_dirty = true;
                let pct = (clamped * 100.0).round() as u32;
                self.status_toast = Some(format!("Window opacity: {pct}%"));
                true
            }
            crate::window_pin::OverlayApplyResult::Unsupported(reason) => {
                self.status_toast = Some(reason.to_string());
                false
            }
            crate::window_pin::OverlayApplyResult::Failed(err) => {
                self.status_toast = Some(format!("Could not change window opacity: {err}"));
                false
            }
        }
    }

    /// Sets and persists the main window's opacity (`0.2..=1.0`). Returns `false` if the active
    /// platform does not support window opacity (e.g. Wayland).
    pub fn set_window_opacity(&mut self, opacity: f32) -> bool {
        let clamped = crate::window_pin::clamp_opacity(opacity);
        if (self.prefs.window_opacity - clamped).abs() < 1e-4 {
            if self.opacity_slider_dirty {
                self.opacity_slider_dirty = false;
                self.save_prefs();
            }
            return true;
        }
        match crate::window_pin::apply_opacity(clamped) {
            crate::window_pin::OverlayApplyResult::Applied
            | crate::window_pin::OverlayApplyResult::PendingWindow => {
                self.prefs.window_opacity = clamped;
                self.opacity_slider_dirty = false;
                self.save_prefs();
                let pct = (clamped * 100.0).round() as u32;
                self.status_toast = Some(format!("Window opacity: {pct}%"));
                true
            }
            crate::window_pin::OverlayApplyResult::Unsupported(reason) => {
                self.status_toast = Some(reason.to_string());
                false
            }
            crate::window_pin::OverlayApplyResult::Failed(err) => {
                self.status_toast = Some(format!("Could not change window opacity: {err}"));
                false
            }
        }
    }

    /// Steps the main window's opacity by `delta` (e.g. `±0.1`), clamped to `0.2..=1.0`.
    pub fn step_window_opacity(&mut self, delta: f32) -> bool {
        let next = ((self.prefs.window_opacity + delta) * 100.0).round() / 100.0;
        self.set_window_opacity(next)
    }

    /// Enables or disables transient mouse click-through overlay mode (never persisted).
    /// Refuses activation when password-locked, fullscreen, without a live native window, without
    /// a visible system tray host escape hatch, or when unsupported (e.g. Wayland).
    /// When disabling, keeps `click_through` armed if the native OS disable fails so the tray
    /// escape hatch stays enabled for retries.
    pub fn set_click_through(&mut self, on: bool) -> bool {
        if !on {
            let was = self.click_through;
            match crate::window_pin::apply_click_through(false) {
                crate::window_pin::OverlayApplyResult::Failed(err) => {
                    self.sync_tray_menu();
                    if !self.is_locked() {
                        self.status_toast = Some(format!(
                            "Could not disable Click-Through Overlay ({err}) — retry from the system tray"
                        ));
                    }
                    return false;
                }
                crate::window_pin::OverlayApplyResult::Applied
                | crate::window_pin::OverlayApplyResult::PendingWindow
                | crate::window_pin::OverlayApplyResult::Unsupported(_) => {
                    self.click_through = false;
                    self.sync_tray_menu();
                    if was && !self.is_locked() {
                        self.status_toast = Some("Click-Through Overlay off".to_string());
                    }
                    return true;
                }
            }
        }
        if self.is_locked() {
            self.click_through = false;
            self.status_toast =
                Some("Unlock Suzaku before enabling Click-Through Overlay".to_string());
            return false;
        }
        if self.viewer_fullscreen {
            self.click_through = false;
            self.status_toast =
                Some("Exit full screen before enabling Click-Through Overlay".to_string());
            return false;
        }
        if !crate::tray_app::tray_is_live() {
            self.click_through = false;
            self.status_toast = Some(
                "Click-Through Overlay requires the system tray icon so you can exit safely"
                    .to_string(),
            );
            return false;
        }
        match crate::tray_app::check_tray_host_for_enable(self.waker.clone()) {
            crate::tray_app::TrayHostAvailability::Available => {}
            crate::tray_app::TrayHostAvailability::Pending => {
                self.click_through = false;
                self.status_toast = Some("Checking system tray…".to_string());
                return false;
            }
            crate::tray_app::TrayHostAvailability::Unavailable => {
                self.click_through = false;
                self.status_toast =
                    Some(crate::tray_app::TRAY_UNAVAILABLE_FOR_CLICK_THROUGH.to_string());
                return false;
            }
        }
        match crate::window_pin::apply_click_through(true) {
            crate::window_pin::OverlayApplyResult::Applied => {
                self.click_through = true;
                crate::tray_app::begin_click_through_session(self.waker.clone());
                self.sync_tray_menu();
                self.status_toast = Some(
                    "Click-Through Overlay on — click the Suzaku system tray icon or uncheck Click-Through Overlay in the tray menu to exit"
                        .to_string(),
                );
                true
            }
            crate::window_pin::OverlayApplyResult::PendingWindow => {
                self.click_through = false;
                self.status_toast = Some(
                    "Open the Suzaku window before enabling Click-Through Overlay".to_string(),
                );
                false
            }
            crate::window_pin::OverlayApplyResult::Unsupported(reason) => {
                self.click_through = false;
                self.status_toast = Some(reason.to_string());
                false
            }
            crate::window_pin::OverlayApplyResult::Failed(err) => {
                self.click_through = false;
                self.status_toast = Some(format!("Could not enable Click-Through Overlay: {err}"));
                false
            }
        }
    }
}

impl DesktopState {
    /// Fetches the notes tiles asked for while drawing (call from the poll hook). Returns `true`
    /// when new notes arrived and the grid should repaint.
    pub fn drain_annotations(&mut self) -> bool {
        let changed = self.annotations.take_dirty();
        if !self.prefs.view.show_annotation {
            return changed;
        }
        let ids = self.annotations.take_wanted();
        if ids.is_empty() {
            return changed;
        }
        let Some(lib) = self.live_library.clone() else {
            self.annotations.fill(&ids, Vec::new());
            return true;
        };
        let cache = Arc::clone(&self.annotations);
        // The fetch is stale if a note is written (cache cleared) before it lands.
        let generation = cache.generation();
        match self.waker.clone() {
            Some(waker) => {
                let fetch_cache = Arc::clone(&cache);
                let spawned = std::thread::Builder::new()
                    .name("suzaku-annotations".to_string())
                    .spawn(move || {
                        let rows = lib.annotations_for(&ids);
                        cache.fill_at(generation, &ids, rows);
                        waker();
                    });
                if spawned.is_err() {
                    // Without this the cache would wait for a fetch that never runs.
                    fetch_cache.abort_fetch();
                }
            }
            None => {
                let rows = lib.annotations_for(&ids);
                cache.fill_at(generation, &ids, rows);
                return true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn test_view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        let theme = crate::theme::PhoenixTheme::for_mode(state.dark);
        let mut root = col().key("test-root").w_full().h_full().fill(theme.bg);
        // Stand-ins for the toolbar buttons the popovers anchor to.
        root = root.child(
            row()
                .w_full()
                .h(42.0)
                .gap(8.0)
                .px(8.0)
                .center_y()
                .child(el().key("header-search").w(300.0).h(30.0))
                .child(el().grow(1.0))
                .child(el().key("header-image-search").size(20.0, 20.0))
                .child(el().key("header-view").size(40.0, 30.0)),
        );
        match state.filter_ui.menu {
            Some(HeaderMenu::Scope) => root = root.child(scope_popover(state, &theme)),
            Some(HeaderMenu::ImageSearch) => root = root.child(image_search_popover(state, &theme)),
            Some(HeaderMenu::View) => root = root.child(view_popover(state, &theme, cx)),
            None => {}
        }
        root
    }

    fn runtime(state: DesktopState) -> Runtime<DesktopState> {
        Runtime::new(state, test_view, (1200.0, 800.0), Env::new(true, 2.0))
    }

    fn open(menu: HeaderMenu) -> Runtime<DesktopState> {
        let mut state = DesktopState {
            active_view: ActiveView::AllItems,
            ..DesktopState::default()
        };
        state.filter_ui.menu = Some(menu);
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt
    }

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is presented"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn the_scope_menu_lists_every_field_and_the_choice_sticks() {
        let mut rt = open(HeaderMenu::Scope);
        for field in ScopeField::ALL {
            assert!(
                rt.presented(&format!("scope-{}", field.key())).is_some(),
                "{field:?}"
            );
        }
        assert!(rt.state.extra.scope.is_default());
        click(&mut rt, "scope-extension");
        assert!(rt.state.extra.scope.extension);
        assert!(
            rt.state.prefs.search_scope.extension,
            "persisted in the preferences"
        );
        click(&mut rt, "scope-notes");
        assert!(!rt.state.extra.scope.notes);
        click(&mut rt, "scope-reset");
        assert!(rt.state.extra.scope.is_default());
        click(&mut rt, "scope-all");
        assert_eq!(rt.state.extra.scope.count(), ScopeField::ALL.len());
        // Escape closes the menu.
        let mut state = rt.state.clone();
        state.close_header_menu();
        assert_eq!(state.filter_ui.menu, None);
    }

    #[test]
    fn a_saved_scope_is_restored_at_startup() {
        let mut state = DesktopState::default();
        let mut prefs = state.prefs.clone();
        prefs.search_scope.folder_name = true;
        state.apply_loaded_prefs(prefs);
        assert!(state.extra.scope.folder_name);
    }

    #[test]
    fn icon_buttons_put_the_icon_before_the_label_with_a_gap() {
        let rt = open(HeaderMenu::ImageSearch);
        let icon = rt
            .presented("image-search-paste-icon")
            .expect("paste icon")
            .0;
        let label = rt
            .elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some("Paste") && e.rect[0] >= icon[0])
            .expect("paste label");
        assert!(
            icon[0] + icon[2] + 4.0 <= label.rect[0],
            "icon {icon:?} label {:?}",
            label.rect
        );
        let rt = open(HeaderMenu::View);
        let icon = rt.presented("view-refresh-icon").expect("refresh icon").0;
        let button = rt.presented("view-refresh").expect("refresh").0;
        assert!(
            icon[0] < button[0] + button[2] / 2.0,
            "the icon leads the label"
        );
    }

    #[test]
    fn the_image_search_panel_offers_file_drop_paste_and_the_selection() {
        let rt = open(HeaderMenu::ImageSearch);
        for key in [
            "image-search-drop",
            "image-search-choose",
            "image-search-paste",
        ] {
            assert!(rt.presented(key).is_some(), "{key}");
        }
        assert!(
            rt.presented("image-search-selected").is_none(),
            "nothing selected"
        );
        let mut state = DesktopState::default();
        state.filter_ui.menu = Some(HeaderMenu::ImageSearch);
        state.selected_item = Some(phoenix_core::ItemId(7));
        state.filter_ui.image_note = Some("That is not an image file".to_string());
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.presented("image-search-selected").is_some());
        assert!(rt.presented("image-search-note").is_some());
        // A paste with no image says so instead of doing nothing.
        rt.update(|s, _| s.image_search_from_clipboard(&rune::ClipboardContent::new("just text")));
        assert_eq!(
            rt.state.filter_ui.image_note.as_deref(),
            Some("The clipboard holds no image")
        );
        assert!(is_image_path(std::path::Path::new("/x/Photo.JPG")));
        assert!(!is_image_path(std::path::Path::new("/x/clip.mp4")));
    }

    #[test]
    fn the_view_popover_edits_layout_thumbnails_sort_and_what_tiles_show() {
        let mut rt = open(HeaderMenu::View);
        for key in [
            "layout-justified",
            "layout-grid",
            "layout-masonry",
            "layout-list",
            "view-thumbs-speed",
            "view-thumbs-quality",
            "sort-opt-created",
            "sort-opt-name",
            "sort-dir-asc",
            "sort-dir-desc",
            "view-show-name",
            "view-show-info",
            "view-show-extension",
            "view-show-ext-label",
            "view-show-annotation",
            "view-show-sidebar",
            "view-show-inspector",
            "view-refresh",
        ] {
            assert!(rt.presented(key).is_some(), "{key} is drawn");
        }
        assert!(
            rt.presented("view-show-subfolders").is_none(),
            "only inside a folder"
        );
        for (key, mode) in [
            ("layout-grid", LayoutMode::Grid),
            ("layout-masonry", LayoutMode::Masonry),
            ("layout-list", LayoutMode::List),
            ("layout-justified", LayoutMode::Justified),
        ] {
            click(&mut rt, key);
            assert_eq!(rt.state.layout_mode, mode);
        }
        click(&mut rt, "view-thumbs-speed");
        assert_eq!(rt.state.prefs.view.thumbnails, ThumbnailMode::Speed);
        click(&mut rt, "view-thumbs-quality");
        assert_eq!(rt.state.prefs.view.thumbnails, ThumbnailMode::Quality);
        click(&mut rt, "sort-opt-name");
        assert_eq!(rt.state.sort_key, SortKey::Name);
        click(&mut rt, "sort-dir-desc");
        assert_eq!(rt.state.sort_dir, SortDir::Desc);
        click(&mut rt, "sort-dir-asc");
        assert_eq!(rt.state.sort_dir, SortDir::Asc);
        assert!(rt.state.show_captions);
        click(&mut rt, "view-show-name");
        assert!(!rt.state.show_captions);
        click(&mut rt, "view-show-extension");
        click(&mut rt, "view-show-annotation");
        click(&mut rt, "view-show-ext-label");
        let v = rt.state.prefs.view;
        assert!(v.show_extension && v.show_annotation && !v.show_extension_label);
        click(&mut rt, "view-show-info");
        assert!(!rt.state.prefs.view.show_item_info);
        click(&mut rt, "view-show-info");
        click(&mut rt, "view-info-size");
        assert!(rt.state.prefs.view.info.size);
        click(&mut rt, "view-info-dimensions");
        assert!(!rt.state.prefs.view.info.dimensions);
        click(&mut rt, "view-info-size");
        assert!(
            rt.state.prefs.view.info.size,
            "the last info field cannot be turned off"
        );
        let inspector = rt.state.inspector_open;
        click(&mut rt, "view-show-inspector");
        assert_ne!(rt.state.inspector_open, inspector);
        let sidebar = rt.state.sidebar_collapsed;
        click(&mut rt, "view-show-sidebar");
        assert_ne!(rt.state.sidebar_collapsed, sidebar);
        click(&mut rt, "view-refresh");
        assert_eq!(rt.state.filter_ui.menu, None, "refresh closes the popover");
    }

    #[test]
    fn subfolder_contents_shows_inside_a_folder() {
        let mut state = DesktopState {
            active_view: ActiveView::SetDetail,
            active_folder: Some(phoenix_core::FolderId(1)),
            ..DesktopState::default()
        };
        state.filter_ui.menu = Some(HeaderMenu::View);
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.state.include_subfolders);
        click(&mut rt, "view-show-subfolders");
        assert!(!rt.state.include_subfolders);
    }

    #[test]
    fn menus_replace_each_other_and_close_the_other_popovers() {
        let mut s = DesktopState {
            crumb_popover_open: true,
            ..DesktopState::default()
        };
        s.toggle_header_menu(HeaderMenu::Scope);
        assert_eq!(s.filter_ui.menu, Some(HeaderMenu::Scope));
        assert!(!s.crumb_popover_open);
        s.toggle_header_menu(HeaderMenu::View);
        assert_eq!(s.filter_ui.menu, Some(HeaderMenu::View));
        s.toggle_header_menu(HeaderMenu::View);
        assert_eq!(s.filter_ui.menu, None);
    }

    #[test]
    fn always_on_top_is_a_persisted_toggle_with_a_visible_state() {
        let _guard = crate::window_pin::lock_overlay_state_for_test();
        let mut state = DesktopState::default();
        assert!(!state.prefs.always_on_top);
        let mut rt = Runtime::new(
            state.clone(),
            |s: &DesktopState, _cx: &mut Cx<DesktopState>| {
                let theme = crate::theme::PhoenixTheme::for_mode(s.dark);
                row()
                    .key("test-root")
                    .child(always_on_top_button(s, &theme))
            },
            (200.0, 60.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let label = |rt: &Runtime<DesktopState>| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("header-always-on-top"))
                .and_then(|e| e.label)
                .unwrap_or_default()
        };
        assert_eq!(label(&rt), "Always on top");
        click(&mut rt, "header-always-on-top");
        assert!(rt.state.prefs.always_on_top, "saved in the preferences");
        assert_eq!(
            label(&rt),
            "Always on top: on",
            "the pin shows its active state"
        );
        click(&mut rt, "header-always-on-top");
        assert!(!rt.state.prefs.always_on_top);
        // The preference round-trips through its JSON file format and old files default to off.
        state.prefs.always_on_top = true;
        let json = serde_json::to_string(&state.prefs).unwrap();
        assert!(
            serde_json::from_str::<crate::state::DesktopPreferences>(&json)
                .unwrap()
                .always_on_top
        );
        assert!(
            !serde_json::from_str::<crate::state::DesktopPreferences>("{}")
                .unwrap()
                .always_on_top
        );
    }

    #[test]
    fn window_opacity_persists_clamped_and_old_settings_default_to_opaque() {
        let mut state = DesktopState::default();
        assert!((state.prefs.window_opacity - 1.0).abs() < f32::EPSILON);

        assert!(state.set_window_opacity(0.05));
        assert!((state.prefs.window_opacity - 0.2).abs() < f32::EPSILON);
        assert_eq!(state.status_toast.as_deref(), Some("Window opacity: 20%"));

        assert!(state.step_window_opacity(0.1));
        assert!((state.prefs.window_opacity - 0.3).abs() < 1e-4);

        assert!(state.set_window_opacity(2.5));
        assert!((state.prefs.window_opacity - 1.0).abs() < f32::EPSILON);

        state.prefs.window_opacity = 0.65;
        let json = serde_json::to_string(&state.prefs).unwrap();
        let parsed: crate::state::DesktopPreferences = serde_json::from_str(&json).unwrap();
        assert!((parsed.window_opacity - 0.65).abs() < 1e-5);
        assert!(
            (serde_json::from_str::<crate::state::DesktopPreferences>("{}")
                .unwrap()
                .window_opacity
                - 1.0)
                .abs()
                < f32::EPSILON,
            "missing window_opacity in old JSON files defaults to 1.0"
        );
    }

    #[test]
    fn click_through_requires_live_tray_and_resets_on_unpin_or_password_lock() {
        let _guard = crate::window_pin::lock_overlay_state_for_test();
        crate::window_pin::init(false, crate::window_pin::DEFAULT_OPACITY);
        crate::window_pin::set_apply_override_for_test(None);
        crate::window_pin::set_overlay_supported_for_test(None);
        crate::tray_app::set_tray_live_for_test(Some(false));
        crate::tray_app::set_tray_host_live_for_test(None);

        let mut state = DesktopState::default();
        assert!(
            !state.set_click_through(true),
            "refused without a live system tray escape hatch"
        );
        assert!(!state.click_through);
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("system tray"))
        );

        // Live tray icon, but missing Linux tray host: refused with plain-language copy.
        crate::tray_app::set_tray_live_for_test(Some(true));
        crate::tray_app::set_tray_host_live_for_test(Some(false));
        assert!(
            !state.set_click_through(true),
            "refused when no visible system tray host is registered"
        );
        let msg = state.status_toast.as_deref().unwrap_or("");
        assert_eq!(msg, crate::tray_app::TRAY_UNAVAILABLE_FOR_CLICK_THROUGH);
        assert!(
            !msg.contains("StatusNotifier") && !msg.contains("D-Bus"),
            "tray error must use plain language without internal jargon: {msg}"
        );

        // Live tray + host, but no live native window (PendingWindow): refused (L1).
        crate::tray_app::set_tray_host_live_for_test(Some(true));
        assert!(
            !state.set_click_through(true),
            "refused without a live window (PendingWindow)"
        );
        assert!(!state.click_through);

        // Fullscreen blocks enabling click-through (H3).
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        state.viewer_fullscreen = true;
        assert!(
            !state.set_click_through(true),
            "refused while already fullscreen"
        );
        assert!(!state.click_through);
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("full screen"))
        );
        state.viewer_fullscreen = false;

        // With live window, live tray, live host, unlocked, non-fullscreen: succeeds, pins
        // natively without mutating prefs.always_on_top or calling save_prefs().
        let _ = DesktopState::take_save_prefs_count_for_test();
        assert!(!state.prefs.always_on_top);
        assert!(state.set_click_through(true));
        assert!(state.click_through);
        assert!(
            !state.prefs.always_on_top,
            "enabling click-through must NOT mutate saved always_on_top"
        );
        assert_eq!(
            DesktopState::take_save_prefs_count_for_test(),
            0,
            "enabling click-through must NOT call save_prefs"
        );
        assert!(crate::window_pin::effective_always_on_top());
        assert!(crate::window_pin::native_pin_state_for_test());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("system tray"))
        );

        // Exiting click-through when prefs.always_on_top == false unpins the native window.
        assert!(state.set_click_through(false));
        assert!(!state.click_through);
        assert!(!state.prefs.always_on_top);
        assert!(!crate::window_pin::effective_always_on_top());
        assert!(!crate::window_pin::native_pin_state_for_test());

        // Engaging password lock clears click-through AND unpins when prefs.always_on_top == false.
        assert!(state.set_click_through(true));
        assert!(crate::window_pin::native_pin_state_for_test());
        state.engage_lock_for_tests();
        assert!(!state.click_through);
        assert!(!crate::window_pin::is_click_through());
        assert!(!crate::window_pin::native_pin_state_for_test());
        assert!(
            !state.set_click_through(true),
            "cannot enable click-through while locked"
        );

        // With explicit Always on Top enabled, failed disable keeps both armed; turning Always
        // on Top off disables click-through and unpins once native disable succeeds.
        state.lock.locked = false;
        state.set_always_on_top(true);
        assert!(state.prefs.always_on_top);
        assert!(state.set_click_through(true));
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Failed("native error".into()),
        ));
        assert!(!state.set_click_through(false));
        assert!(state.click_through);
        assert!(crate::window_pin::is_click_through());
        // Turning Always on Top off does not silently clear click-through if disable fails.
        state.set_always_on_top(false);
        assert!(state.click_through);
        assert!(state.prefs.always_on_top);

        // Turning Always on Top off automatically disables click-through once disable succeeds.
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        state.set_always_on_top(false);
        assert!(!state.click_through);
        assert!(!crate::window_pin::is_click_through());
        assert!(!crate::window_pin::native_pin_state_for_test());

        // Locking while prefs.always_on_top == true clears click-through but keeps native pin on.
        state.set_always_on_top(true);
        assert!(state.set_click_through(true));
        state.engage_lock_for_tests();
        assert!(!state.click_through);
        assert!(!crate::window_pin::is_click_through());
        assert!(
            crate::window_pin::native_pin_state_for_test(),
            "saved always_on_top == true remains pinned after lock clears click-through"
        );

        // Unsupported platform (e.g. Wayland) reports gracefully without enabling click-through.
        state.lock.locked = false;
        state.set_always_on_top(false);
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Unsupported("Wayland unsupported"),
        ));
        assert!(!state.set_click_through(true));
        assert!(!state.click_through);
        assert_eq!(state.status_toast.as_deref(), Some("Wayland unsupported"));
        assert!(!state.set_window_opacity(0.5));
        assert_eq!(state.status_toast.as_deref(), Some("Wayland unsupported"));

        crate::window_pin::set_apply_override_for_test(None);
        crate::tray_app::set_tray_host_live_for_test(None);
        crate::tray_app::set_tray_live_for_test(None);
    }

    #[test]
    fn opacity_slider_drag_does_not_save_on_move_and_saves_once_on_release() {
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        crate::window_pin::set_overlay_supported_for_test(Some(true));
        let mut rt = Runtime::new(
            DesktopState::default(),
            |s: &DesktopState, _cx: &mut Cx<DesktopState>| {
                let theme = crate::theme::PhoenixTheme::for_mode(s.dark);
                row()
                    .key("test-root")
                    .child(window_opacity_slider(s, &theme))
            },
            (220.0, 60.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let rail = rt
            .presented("board-tool-window-opacity-rail")
            .expect("opacity rail")
            .0;
        let y = rail[1] + rail[3] / 2.0;

        let _ = DesktopState::take_save_prefs_count_for_test();
        rt.pointer_down(rail[0] + rail[2] * 0.5, y);
        rt.frame(0.0);
        rt.pointer_move(rail[0] + rail[2] * 0.25, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(rail[0] + rail[2] * 0.1, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            DesktopState::take_save_prefs_count_for_test(),
            0,
            "drag down/move must not call save_prefs on every move (M2)"
        );
        assert!(rt.state.prefs.window_opacity < 0.4);

        rt.pointer_up(rail[0] + rail[2] * 0.1, y);
        rt.frame(0.0);
        assert_eq!(
            DesktopState::take_save_prefs_count_for_test(),
            1,
            "releasing the slider persists once on Phase::Up"
        );

        // On unsupported Wayland, the slider displays 100% rather than a misleading saved < 100%.
        crate::window_pin::set_overlay_supported_for_test(Some(false));
        rt.update(|_, _| {});
        rt.frame(0.0);
        let label_text = rt
            .elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some("100%"))
            .and_then(|e| e.text);
        assert_eq!(
            label_text.as_deref(),
            Some("100%"),
            "unsupported platform shows 100% instead of misleading saved opacity (L2)"
        );
        crate::window_pin::set_overlay_supported_for_test(None);
        crate::window_pin::set_apply_override_for_test(None);
    }

    #[test]
    fn click_through_pill_persists_past_toast_expiry_in_library_moodboard_and_viewer() {
        let _guard = crate::window_pin::lock_overlay_state_for_test();
        crate::window_pin::init(false, crate::window_pin::DEFAULT_OPACITY);
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        crate::tray_app::set_tray_live_for_test(Some(true));
        crate::tray_app::set_tray_host_live_for_test(Some(true));

        let mut state = crate::demo_state(true, ActiveView::AllItems);
        assert!(state.set_click_through(true));
        assert!(state.click_through);
        assert!(!state.prefs.always_on_top);
        assert!(crate::window_pin::native_pin_state_for_test());

        let mut rt = Runtime::new(state, crate::view, (1280.0, 820.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // 1. Visible in library view alongside status_toast and busy_chip with zero vertical overlap.
        rt.update(|s, _| {
            s.actions.running = true;
            s.actions.run_label = "Tagging 4 items…".to_string();
        });
        rt.frame(0.0);
        let pill_rect = rt
            .presented("click-through-pill")
            .expect("persistent pill in library view")
            .0;
        let toast_rect = rt.presented("status-toast").expect("status toast").0;
        let busy_rect = rt.presented("actions-busy").expect("busy chip").0;
        assert!(
            pill_rect[1] + pill_rect[3] <= toast_rect[1],
            "pill {pill_rect:?} must not overlap status_toast {toast_rect:?}"
        );
        assert!(
            toast_rect[1] + toast_rect[3] <= busy_rect[1],
            "status_toast {toast_rect:?} must not overlap busy_chip {busy_rect:?}"
        );

        // 2. Pill stays visible well past toast expiry (> 10s) and after another toast overwrites status_toast.
        rt.update(|s, tx| {
            let _ = crate::on_poll(s, 10.0, tx);
            let _ = crate::on_poll(s, 25.0, tx);
        });
        assert!(
            rt.state.status_toast.is_none(),
            "initial status_toast expired"
        );
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(
            rt.presented("click-through-pill").is_some(),
            "persistent pill remains visible after toast expires"
        );
        assert!(rt.presented("status-toast").is_none());

        rt.update(|s, _| {
            s.status_toast = Some("Copied link".to_string());
        });
        rt.frame(0.0);
        assert!(
            rt.presented("click-through-pill").is_some(),
            "persistent pill survives unrelated status_toast overwrite"
        );
        assert!(rt.presented("status-toast").is_some());

        // 3. Visible in Moodboard view (ActiveView::Board).
        rt.update(|s, _| {
            s.active_view = ActiveView::Board;
        });
        rt.frame(0.0);
        assert!(
            rt.presented("click-through-pill").is_some(),
            "persistent pill shown in moodboard view"
        );

        // 4. Visible in Viewer view without overlapping status_toast or busy_chip.
        rt.update(|s, _| {
            s.viewer_open = true;
        });
        rt.frame(0.0);
        let v_pill = rt
            .presented("click-through-pill")
            .expect("persistent pill in viewer")
            .0;
        let v_toast = rt.presented("status-toast").expect("viewer toast").0;
        let v_busy = rt.presented("actions-busy").expect("viewer busy chip").0;
        assert!(
            v_pill[1] + v_pill[3] <= v_toast[1],
            "viewer pill {v_pill:?} must not overlap status_toast {v_toast:?}"
        );
        assert!(
            v_toast[1] + v_toast[3] <= v_busy[1],
            "viewer toast {v_toast:?} must not overlap busy_chip {v_busy:?}"
        );

        // 5. Native reset reconciliation in on_poll returns true so Rune repaints, clears
        //    state.click_through, removes pill, and restores native pin to DESIRED (false).
        crate::window_pin::simulate_window_recreate_for_test();
        let mut reconciled_dirty = false;
        rt.update(|s, tx| {
            reconciled_dirty = crate::on_poll(s, 26.0, tx);
        });
        assert!(
            reconciled_dirty,
            "on_poll must return true when native click-through reset reconciles state"
        );
        assert!(!rt.state.click_through);
        assert!(!crate::window_pin::native_pin_state_for_test());
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(
            rt.presented("click-through-pill").is_none(),
            "pill disappears once click-through is turned off"
        );

        // 6. Async tray disappearance handled inside on_poll also returns true so Rune repaints.
        rt.update(|s, _| {
            assert!(s.set_click_through(true));
        });
        rt.frame(0.0);
        assert!(rt.presented("click-through-pill").is_some());
        crate::tray_app::set_tray_host_live_for_test(Some(false));
        let mut tray_lost_dirty = false;
        rt.update(|s, tx| {
            tray_lost_dirty = crate::on_poll(s, 27.0, tx);
        });
        assert!(
            tray_lost_dirty,
            "on_poll must return true when tray polling disables click-through / updates toast"
        );
        assert!(!rt.state.click_through);
        assert!(!crate::window_pin::native_pin_state_for_test());
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(rt.presented("click-through-pill").is_none());

        crate::tray_app::set_tray_host_live_for_test(None);
        crate::tray_app::set_tray_live_for_test(None);
        crate::window_pin::set_apply_override_for_test(None);
    }
}
