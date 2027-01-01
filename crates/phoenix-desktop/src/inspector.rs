//! Docked right-hand metadata Inspector in the Eagle 4/5 + Muse desktop idiom: a flush split
//! pane with a docked header, a clean aspect-fit preview over a crisp proportional colour bar,
//! a compact file header with an inline five-star rating, a flat key/value property table, the
//! native luminance histogram and the file's embedded text metadata (PNG chunks, the Stable
//! Diffusion prompt, the container header), dense tag chips and a docked action strip.
//!
//! A selected video plays inline in the preview (its own muted, looping `rune::Player` with a
//! play / mute / Open in Default Player bar) only while no viewer is open, so the two never
//! play at once. Every write action honours Read-Only Mode (`DesktopState::reject_if_read_only`).
//!
//! The panel always has something to say: a full item inspector for one selected item, a batch
//! inspector for a multi-selection, and a folder / set inspector while browsing sets, so it is
//! never a dead "No selection" box.
//!
//! Every measurement matches the global desktop chrome (`TOOLBAR_HEIGHT` / `STATUS_BAR_HEIGHT`)
//! so the panel's hairlines run continuously with the toolbar and status bar beside it: no
//! floating rounded card, no glass pills and no iOS grouped list.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;

use rune::{
    Align, Color, Cx, El, Key, KeyEvent, LineCap, Player, PlayerState, ScrollSpec, Shape,
    SurfaceFit, TextEdit, Tx, col, el, icon, row, text, text_input,
};

use phoenix_core::{
    ColorSwatch, ContentRating, FolderId, Item, ItemId, MAX_RATING, MediaKind, TagAssignment,
    TagId, TagPredicate,
};

use rune_kit::{ScrollBar, ScrollBarStyle};

use crate::assets;
use crate::dialogs::Dialog;
use crate::panel_dock::{DockHeader, DockPanel};
use crate::sidebar::format_count;
use crate::state::{ActiveView, DesktopState, HistogramChannel, InspectorExtraMeta, SettingsTab};
use crate::tag_suggest::TagFieldTarget;
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, STATUS_BAR_HEIGHT, TOOLBAR_HEIGHT, TYPE_BODY_SEMIBOLD, TYPE_CONTROL, TYPE_META,
    TYPE_META_MEDIUM, TYPE_META_TABULAR, TYPE_MICRO, TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD,
    TYPE_MICRO_TABULAR, TYPE_PROP_LABEL, TYPE_PROP_VALUE, TYPE_TAG, TYPE_TITLE, rgba,
};

/// Docked inspector pane width (border-box): spacious 320 pt rail matching Eagle 4/5 proportions
/// so larger 12.5–13 pt tags, 2-column histogram telemetry, and full dates breathe cleanly.
pub(crate) const PANEL_WIDTH: f32 = 320.0;
/// Multi-channel GPU vector RGB histogram height.
const HISTOGRAM_HEIGHT: f32 = 96.0;
/// Embedded-metadata rows shown before the list is clipped.
const MAX_METADATA_ROWS: usize = 8;
/// Right padding of the scrolling body: 12 pt inset plus room for the visible scrollbar.
const SCROLL_GUTTER: f32 = 16.0;
/// Height of the compact "no preview" banner that replaces an empty preview frame.
const MISSING_PREVIEW_HEIGHT: f32 = 72.0;

/// Renders the docked right inspector: the full single-item stack, the batch summary for a
/// multi-selection, the folder / set inspector while browsing sets, or a short empty hint.
pub fn inspector_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
    width: f32,
) -> El {
    let trailing = header_trailing_inset(state, cx.chrome_insets().trailing);
    inspector_view_with_insets(state, theme, cx, width, DockHeader::new(0.0, trailing))
}

pub(crate) fn inspector_view_with_insets(
    state: &DesktopState,
    theme: &PhoenixTheme,
    _cx: &mut Cx<DesktopState>,
    width: f32,
    dock: DockHeader,
) -> El {
    // The inline video preview plays only while no viewer is open (the viewer owns playback).
    sync_inspector_video(state);
    let catalog = TagCatalogRef::State(&state.tag_catalog);
    let mode = InspectorMode::of(state);
    let content: Vec<El> = match mode {
        InspectorMode::Multi => vec![multi_panel(state, theme)],
        InspectorMode::Item => match &state.selected_item_detail {
            Some(item) => item_panel(
                item,
                state,
                theme,
                catalog,
                width - ui::PAD_PANEL - SCROLL_GUTTER,
            ),
            None => vec![empty_panel(state, theme)],
        },
        InspectorMode::Folder => match state.active_folder {
            Some(id) => vec![folder_panel(state, id, theme)],
            None => vec![empty_panel(state, theme)],
        },
        InspectorMode::Empty => vec![empty_panel(state, theme)],
    };

    let mut panel = col()
        .key("inspector")
        .transition(rune::Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .w(width)
        .h_full()
        .min_h(0.0)
        .fill(theme.sidebar)
        .child(header(state, theme, dock, mode));
    if dock.trailing > 0.0 {
        panel = panel.child(nav_subbar(state, theme, mode, dock));
    }
    // A visible native scrollbar inside a right gutter, so long stacks (histogram, auto-tagger,
    // properties, similar) read as scrollable.
    let scroll_bar = ScrollBarStyle::native(
        theme.text_tertiary.alpha(0.50),
        theme.text_secondary.alpha(0.85),
    )
    .inside()
    .always_visible();
    panel = panel.child(
        col()
            .key("inspector-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .pl(12.0)
            .pr(SCROLL_GUTTER)
            .pt(10.0)
            .gap(12.0)
            .scroll(ScrollSpec::default())
            .scroll_edge_fade(18.0)
            .children(content)
            // Trailing bottom breathing room (Rune's `scroll_overflow` does not count
            // container `pb`, so without a trailing spacer the last section clips flush).
            .child(el().key("inspector-scroll-pad").w_full().h(16.0))
            .scroll_bar_styled(scroll_bar),
    );

    match mode {
        InspectorMode::Item => panel = panel.child(actions_bar(state, theme)),
        InspectorMode::Folder => panel = panel.child(folder_actions_bar(state, theme)),
        // Keep the global bottom hairline continuous even when empty or multi-selected: the
        // batch inspector carries its own action buttons inside the scrolling body.
        InspectorMode::Multi | InspectorMode::Empty => {
            panel = panel.child(
                row()
                    .key("inspector-footer-empty")
                    .w_full()
                    .h(STATUS_BAR_HEIGHT)
                    .border_sides([1.0, 0.0, 0.0, 0.0], theme.border),
            );
        }
    }
    panel
}

/// What the docked pane is currently describing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectorMode {
    /// One selected item with a loaded detail record.
    Item,
    /// More than one selected item: the batch inspector.
    Multi,
    /// No item selected while browsing sets: the active folder / set.
    Folder,
    /// Nothing to describe yet.
    Empty,
}

impl InspectorMode {
    fn of(state: &DesktopState) -> Self {
        if state
            .active_folder
            .is_some_and(|fid| state.is_folder_locked(fid))
        {
            return Self::Empty;
        }
        if state.multi_selection.len() > 1 {
            return Self::Multi;
        }
        // Browsing the sets grid with an active folder describes that folder even if a stale
        // item detail is still cached from the previous view.
        if state.active_view == ActiveView::SetsGrid && state.active_folder.is_some() {
            return Self::Folder;
        }
        if state.selected_item_detail.is_some() {
            return Self::Item;
        }
        if state.active_folder.is_some() {
            return Self::Folder;
        }
        Self::Empty
    }
}

/// How far the window's own controls (the Windows / GNOME caption buttons) reach into the
/// inspector header. The inspector is the window's rightmost pane unless the assistant is
/// docked beside it; the lightbox viewer never shows the assistant, so there it always is.
fn header_trailing_inset(state: &DesktopState, chrome_trailing: f32) -> f32 {
    if state.assistant_open && !state.viewer_open {
        0.0
    } else {
        chrome_trailing.max(0.0)
    }
}

/// Inspector header: `Info` titlebar band docked to the 42 pt toolbar hairline.
/// When OS caption buttons (`— □ ×` on Windows/Linux) occupy the trailing corner (`trailing > 0`),
/// the titlebar stays purely `"Info"` + generous window-drag space while the item counter and
/// `<`/`>` steppers sit on a full-width sub-bar directly below — guaranteeing ZERO overlap even
/// with 7-digit library counts (`90 / 1,508,099`) at narrow inspector widths.
fn header(state: &DesktopState, theme: &PhoenixTheme, dock: DockHeader, mode: InspectorMode) -> El {
    let leading = dock.leading;
    let trailing = dock.trailing;
    let mut bar = row()
        .key("inspector-header")
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .pl(12.0 + leading.max(0.0))
        .pr(12.0 + trailing.max(0.0))
        .gap(ui::GAP_INLINE)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .clip_rounded(0.0)
        .window_drag()
        .on_secondary_press(|s: &mut DesktopState, press, tx| {
            if !s.viewer_open {
                crate::panel_dock::open_dock_menu_at(s, DockPanel::Info, press, tx);
            }
        })
        .child(
            text(state.tr("viewer.info"))
                .font(ui::TYPE_PANEL_HEADING)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if trailing <= 0.0 {
        if shows_steppers(mode) {
            bar = bar
                .child(
                    text(position_label(state))
                        .key("inspector-position")
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.text_tertiary),
                )
                .child(icon_button(
                    "inspector-prev",
                    "Previous item",
                    &assets::CARET_LEFT,
                    theme,
                    |s: &mut DesktopState| s.select_prev_item(),
                ))
                .child(icon_button(
                    "inspector-next",
                    "Next item",
                    &assets::CARET_RIGHT,
                    theme,
                    |s: &mut DesktopState| s.select_next_item(),
                ));
        }
        if !state.viewer_open {
            bar = bar.child(dock.move_button(DockPanel::Info, theme));
        }
        bar = bar.child(close_button(theme));
    }
    bar
}

/// The single-item `<` `>` steppers would replace a multi-selection or leave the folder
/// summary, so they only show while describing one item (or nothing yet).
fn shows_steppers(mode: InspectorMode) -> bool {
    matches!(mode, InspectorMode::Item | InspectorMode::Empty)
}

/// `×`: closes the Info pane (the Viewer's inspector while the Viewer is open).
fn close_button(theme: &PhoenixTheme) -> El {
    icon_button(
        "inspector-close",
        "Close Info panel",
        &assets::X_MARK,
        theme,
        |s: &mut DesktopState| {
            if s.viewer_open {
                s.viewer_inspector_open = false;
            } else {
                s.inspector_open = false;
            }
        },
    )
}

/// Full-width item position & prev/next stepper bar rendered directly beneath the 42 pt titlebar
/// whenever OS caption buttons occupy the top-right corner of the Inspector sheet.
fn nav_subbar(
    state: &DesktopState,
    theme: &PhoenixTheme,
    mode: InspectorMode,
    dock: DockHeader,
) -> El {
    let mut bar = row()
        .key("inspector-nav-bar")
        .w_full()
        .h(30.0)
        .px(12.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border);
    if shows_steppers(mode) {
        bar = bar
            .child(
                text(position_label(state))
                    .key("inspector-position")
                    .font(TYPE_MICRO_TABULAR)
                    .color(theme.text_secondary)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(icon_button(
                "inspector-prev",
                "Previous item",
                &assets::CARET_LEFT,
                theme,
                |s: &mut DesktopState| s.select_prev_item(),
            ))
            .child(icon_button(
                "inspector-next",
                "Next item",
                &assets::CARET_RIGHT,
                theme,
                |s: &mut DesktopState| s.select_next_item(),
            ));
    } else {
        bar = bar.child(el().grow(1.0));
    }
    // With caption buttons in the corner, dock-move and `×` sit flush right on this bar (as in Assistant).
    if !state.viewer_open {
        bar = bar.child(dock.move_button(DockPanel::Info, theme));
    }
    bar.child(close_button(theme))
}

/// `"{position} / {total}"`: the selected item's place in the window, against the active set's
/// item count (the design shows `15 / 66` for a 56-item rendered window inside a 66-item set).
fn position_label(state: &DesktopState) -> String {
    let position = state
        .selected_item
        .and_then(|id| state.store.index_of(id))
        .map(|index| index + 1);
    let total = state
        .active_folder
        .and_then(|id| state.folder(id))
        .map(|folder| folder.item_count)
        .filter(|count| *count > 0)
        .unwrap_or(state.matching_items());
    match position {
        Some(position) => format!(
            "{} / {}",
            format_count(position as u32),
            format_count(total)
        ),
        None => format!("— / {}", format_count(total)),
    }
}

/// Crisp 26 pt caret button used by the docked header.
fn icon_button(
    key: &'static str,
    label: &'static str,
    glyph: &'static rune::Icon,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    el().key(key)
        .size(26.0, 26.0)
        .radius(5.0)
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .hover_fill(theme.hover)
        .on_press(on_press)
        .child(icon(glyph, 15.0).color(theme.text_secondary))
}

/// Empty state: shown while nothing is selected and no multi-selection is active.
fn empty_panel(state: &DesktopState, theme: &PhoenixTheme) -> El {
    col()
        .key("inspector-empty")
        .w_full()
        .py(32.0)
        .gap(ui::GAP_INLINE)
        .center()
        .child(icon(&assets::IMAGE_OUTLINE, 28.0).color(theme.accent))
        .child(
            text(state.tr("inspector.no_selection"))
                .font(TYPE_TITLE)
                .color(theme.text_secondary),
        )
        .child(
            text(state.tr("inspector.select_to_inspect"))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        )
}

// ── Folder / set inspector ──────────────────────────────────────────────────────────────────

/// Folder / set inspector, shown while browsing sets with an active folder: the cover preview,
/// the folder name, its parent creator/category, the set and item counts and a real
/// `Open all items` action, so the pane is never a dead "No selection" box.
fn folder_panel(state: &DesktopState, folder_id: FolderId, theme: &PhoenixTheme) -> El {
    if state.is_folder_locked(folder_id) {
        return empty_panel(state, theme);
    }
    let folder = state.folder(folder_id);
    let meta = state.folder_meta.get(&folder_id);
    let name = folder
        .map(|folder| folder.name.clone())
        .unwrap_or_else(|| format!("Folder {}", folder_id.0));
    let parent = folder
        .and_then(|folder| folder.parent_id)
        .and_then(|parent_id| state.folder(parent_id))
        .map(|f| f.name.clone());
    let kind_label = "Folder";
    // Direct children are the authoritative subfolder count; the cached meta only backs it up
    // before the folder tree has been loaded.
    let child_count = {
        let live = state.child_folder_count(folder_id) as u32;
        if live > 0 {
            live
        } else {
            meta.map_or(0, |meta| meta.child_count.max(meta.set_count))
        }
    };
    // Recursive count (this folder plus every descendant) when the library measured it.
    let item_count = meta
        .map(|meta| meta.recursive_item_count)
        .filter(|count| *count > 0)
        .or_else(|| folder.map(|folder| folder.item_count))
        .unwrap_or(0);
    let pinned = folder.is_some_and(|folder| folder.pinned);

    let mut cover = el()
        .key("folder-cover")
        .w_full()
        .h(196.0)
        .radius(ui::RADIUS_SMALL)
        .clip_rounded(ui::RADIUS_SMALL)
        .fill(theme.card)
        .border(1.0, theme.border);
    match meta.and_then(|meta| meta.cover_path.as_deref()) {
        Some(path) => {
            if let Some(pixels) = assets::load_tile_async(path, state.waker.clone()) {
                cover = cover.pixels_fit(&pixels, SurfaceFit::Fit);
            } else {
                cover = cover.child(
                    row()
                        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .center()
                        .child(folder_monogram(&name, theme)),
                );
            }
        }
        None => {
            cover = cover.child(
                row()
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .center()
                    .child(folder_monogram(&name, theme)),
            );
        }
    }
    cover = cover.child(
        el().key("folder-kind-badge")
            .pin(Some(8.0), Some(8.0), None, None)
            .h(18.0)
            .px(6.0)
            .radius(4.0)
            .center()
            .fill(theme.scrim)
            .child(
                text(kind_label.to_uppercase())
                    .font(TYPE_MICRO_CONTROL)
                    .color(theme.on_scrim),
            ),
    );

    let mut rows = col()
        .key("folder-kv-table")
        .w_full()
        .child(property_row(
            PropertyRow {
                key: "kv-folder-parent",
                label: "Parent",
                value: value_text(parent.as_deref().unwrap_or("Top level"), theme.text_primary),
                trailing: None,
                action: RowAction::None,
            },
            theme,
            false,
        ))
        .child(property_row(
            PropertyRow {
                key: "kv-folder-sets",
                label: "Subfolders",
                value: value_text(&format_count(child_count), theme.text_primary),
                trailing: None,
                action: RowAction::None,
            },
            theme,
            false,
        ))
        .child(property_row(
            PropertyRow {
                key: "kv-folder-items",
                label: "Items",
                value: value_text(&format_count(item_count), theme.text_primary),
                trailing: None,
                action: RowAction::None,
            },
            theme,
            true,
        ));

    rows = rows.child(folder_notes_editor(state, folder_id, theme));

    col()
        .key("folder-panel")
        .w_full()
        .gap(10.0)
        .child(cover)
        .child(
            text(name.clone())
                .key("folder-name")
                .font(TYPE_TITLE)
                .color(theme.text_primary)
                .truncate(),
        )
        .child(
            text(format!(
                "{kind_label} · {} · {}",
                count_label(child_count, "subfolder"),
                count_label(item_count, "item")
            ))
            .key("folder-meta-line")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary),
        )
        .child(section_head("folder-details-head", "DETAILS", theme))
        .child(rows)
        .child(folder_pin_button(folder_id, pinned, theme))
        .child(
            el().key("folder-open-all")
                .w_full()
                .h(28.0)
                .radius(5.0)
                .center()
                .role("button")
                .label(format!("Open all items in {name}"))
                .focusable(true)
                .fill(theme.accent_fill)
                .hover_fill(theme.action_hover())
                .on_press(move |state: &mut DesktopState| open_folder_items(state, folder_id))
                .child(
                    text("Open all items")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.on_accent),
                ),
        )
}

/// `1 item` / `5,214 items`.
/// Editable folder notes: the field shows the folder's saved description (loaded once per
/// folder) and saves on Enter or when focus leaves.
fn folder_notes_editor(state: &DesktopState, folder_id: FolderId, theme: &PhoenixTheme) -> El {
    let saved = state
        .folder(folder_id)
        .and_then(|f| f.description.clone())
        .unwrap_or_default();
    let edit = if state.folder_description_target == Some(folder_id) {
        state.folder_description_edit.clone()
    } else {
        TextEdit::new(&saved)
    };
    col()
        .key("folder-description")
        .w_full()
        .gap(4.0)
        .mt(4.0)
        .child(section_head("folder-notes-head", "NOTES", theme))
        .child(
            text_input(&edit, TYPE_META)
                .key("folder-description-input")
                .label("Folder notes")
                .w_full()
                .min_h(52.0)
                .padding(8.0)
                .radius(ui::RADIUS_SMALL)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .focusable(true)
                .max_len(2000)
                .placeholder("Add notes about this folder…", theme.text_tertiary)
                .color(theme.text_secondary)
                .caret_color(theme.accent)
                .selection_color(theme.accent.alpha(0.25))
                .on_edit(move |s: &mut DesktopState| {
                    s.load_folder_description_edit(folder_id);
                    &mut s.folder_description_edit
                })
                .on_submit(move |s: &mut DesktopState, _tx| {
                    let text = s.folder_description_edit.text.clone();
                    if folder_description_changed(s, folder_id, &text)
                        && s.reject_if_read_only("edit folder notes")
                    {
                        return;
                    }
                    s.apply_folder_description(folder_id, &text);
                })
                .on_focus_change(move |s: &mut DesktopState, focused: bool, _tx: &mut Tx| {
                    if !focused && s.folder_description_target == Some(folder_id) {
                        let text = s.folder_description_edit.text.clone();
                        if folder_description_changed(s, folder_id, &text)
                            && s.reject_if_read_only("edit folder notes")
                        {
                            return;
                        }
                        s.apply_folder_description(folder_id, &text);
                    }
                }),
        )
}

fn count_label(count: u32, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{} {noun}s", format_count(count))
    }
}

/// Pin / Unpin toggle for the described folder (stored in Suzaku's database only).
fn folder_pin_button(folder_id: FolderId, pinned: bool, theme: &PhoenixTheme) -> El {
    let label = if pinned { "Unpin folder" } else { "Pin folder" };
    el().key("folder-pin")
        .w_full()
        .h(28.0)
        .px(8.0)
        .gap(ui::GAP_INLINE)
        .radius(5.0)
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .fill(if pinned { theme.selrow } else { theme.ctl })
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .on_press(move |state: &mut DesktopState| toggle_folder_pin(state, folder_id))
        .child(icon(&assets::PIN, ui::ICON_INLINE).color(if pinned {
            theme.accent
        } else {
            theme.text_secondary
        }))
        .child(text(label).font(TYPE_CONTROL).color(theme.text_primary))
}

/// Whether `text` would change `folder`'s saved notes (so an unchanged blur never toasts).
fn folder_description_changed(state: &DesktopState, folder: FolderId, text: &str) -> bool {
    let trimmed = text.trim();
    let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
    !state.folder(folder).is_some_and(|f| f.description == value)
}

/// Flips a folder's pinned flag in memory and in the live library.
fn toggle_folder_pin(state: &mut DesktopState, id: FolderId) {
    if state.reject_if_read_only("pin folders") {
        return;
    }
    let Some(folder) = state.folders.iter().find(|folder| folder.id == id) else {
        return;
    };
    let pinned = !folder.pinned;
    let name = folder.name.clone();
    if !state.persist(|lib| lib.toggle_folder_pinned(id, pinned)) {
        return;
    }
    if let Some(folder) = state.folders.iter_mut().find(|folder| folder.id == id) {
        folder.pinned = pinned;
    }
    state.touch_folder_tree();
    state.status_toast = Some(if pinned {
        format!("Pinned “{name}”")
    } else {
        format!("Unpinned “{name}”")
    });
}

/// Muted monogram shown in place of a resolved folder cover.
fn folder_monogram(name: &str, theme: &PhoenixTheme) -> El {
    let glyph = name
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default();
    text(if glyph.is_empty() {
        "#".to_string()
    } else {
        glyph
    })
    .key("folder-monogram")
    .font(TYPE_TITLE)
    .color(theme.accent)
}

/// Opens the folder's item grid: the Sets screen's set detail with that folder active.
fn open_folder_items(state: &mut DesktopState, id: FolderId) {
    state.cancel_board_crop();
    state.active_view = ActiveView::SetDetail;
    state.active_folder = Some(id);
    state.selected_item = None;
    state.selected_item_detail = None;
    state.sync_tag_popup_after_detail_clear();
    state.multi_selection.clear();
    state.sync_batch_edits_selection();
    state.hovered_set = None;
    state.reset_scroll();
    state.refresh_live_query();
}

/// Every selected item id, sorted so the batch inspector renders deterministically.
fn selected_ids(state: &DesktopState) -> Vec<ItemId> {
    let mut ids: Vec<ItemId> = state.multi_selection.iter().copied().collect();
    ids.sort_by_key(|id| id.0);
    ids
}

/// Multi-select batch inspector: the count, the combined size, a batch five-star rating and the
/// batch actions (favourite / unfavourite all, mark all seen, tag all, side-by-side compare for
/// exactly two, move all to the Suzaku Trash). Source files are never touched.
fn multi_panel(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let count = state.multi_selection.len();
    // Single pass over hydrated resident rows (never 4x full scans per frame).
    let mut total_bytes: u64 = 0;
    let mut common_rating: Option<u8> = None;
    let mut favourites: usize = 0;
    let mut loaded: usize = 0;
    for summary in state
        .store
        .resident()
        .filter(|summary| state.multi_selection.contains(&summary.id))
    {
        total_bytes = total_bytes.saturating_add(summary.size_bytes);
        common_rating = Some(match common_rating {
            None => summary.rating,
            Some(prev) if prev == summary.rating => prev,
            Some(_) => 0,
        });
        if summary.favourite {
            favourites += 1;
        }
        loaded += 1;
    }
    let common_rating = common_rating.unwrap_or(0);

    let mut actions = col()
        .key("multi-actions")
        .w_full()
        .gap(ui::GAP_INLINE)
        .child(batch_button(
            "multi-fav-all",
            "Favorite all",
            &assets::HEART_FILLED,
            theme,
            false,
            |state: &mut DesktopState| batch_set_favourite(state, true),
        ))
        .child(batch_button(
            "multi-unfav-all",
            "Unfavorite all",
            &assets::HEART_OUTLINE,
            theme,
            false,
            |state: &mut DesktopState| batch_set_favourite(state, false),
        ))
        .child(batch_button(
            "multi-seen-all",
            "Mark all seen",
            &assets::EYE_DOT,
            theme,
            false,
            |state: &mut DesktopState| {
                // One transaction for the whole selection (and one Undo step).
                if state.reject_if_item_edit_blocked("mark items seen") {
                    return;
                }
                let ids = selected_ids(state);
                state.apply_items_seen(&ids, true);
                state.status_toast = Some(format!("Marked {} items seen", ids.len()));
            },
        ));
    if count == 2 {
        actions = actions.child(batch_button(
            "multi-compare",
            "Compare 2 side by side",
            &assets::COMPARE,
            theme,
            false,
            open_compare,
        ));
    }
    actions = actions.child(batch_button(
        "multi-export",
        "Export selection…",
        &assets::EXPORT,
        theme,
        false,
        |state: &mut DesktopState| state.open_dialog(crate::dialogs::Dialog::Export),
    ));
    actions = if state.trash_view {
        actions.child(batch_button(
            "multi-restore",
            "Restore all selected",
            &assets::UNDO,
            theme,
            false,
            |state: &mut DesktopState| {
                if !state.reject_if_item_edit_blocked("restore items from Trash") {
                    state.restore_selected_from_trash();
                }
            },
        ))
    } else {
        actions.child(batch_button(
            "multi-trash",
            "Move all to Suzaku Trash",
            &assets::TRASH,
            theme,
            true,
            batch_trash,
        ))
    };

    col()
        .key("multi-summary")
        .w_full()
        .gap(ui::GAP_ROW)
        .child(
            text(format!("{count} items selected"))
                .key("multi-title")
                .font(TYPE_TITLE)
                .color(theme.text_primary),
        )
        .child(
            col()
                .key("kv-table")
                .w_full()
                .child(property_row(
                    PropertyRow {
                        key: "multi-items",
                        label: "Items",
                        value: value_text(&format_count(count as u32), theme.text_primary),
                        trailing: None,
                        action: RowAction::None,
                    },
                    theme,
                    false,
                ))
                .child(property_row(
                    PropertyRow {
                        key: "multi-size",
                        label: "Total size",
                        value: value_text(
                            &if loaded < count {
                                format!("{} (of {loaded} loaded)", format_bytes(total_bytes))
                            } else {
                                format_bytes(total_bytes)
                            },
                            theme.text_primary,
                        ),
                        trailing: None,
                        action: RowAction::None,
                    },
                    theme,
                    false,
                ))
                .child(property_row(
                    PropertyRow {
                        key: "multi-favourites",
                        label: "Favorites",
                        value: value_text(
                            &if loaded < count {
                                format!("{favourites} of {loaded} loaded")
                            } else {
                                format!("{favourites} of {count}")
                            },
                            theme.text_primary,
                        ),
                        trailing: None,
                        action: RowAction::None,
                    },
                    theme,
                    true,
                )),
        )
        .child(
            row()
                .key("multi-rating-head")
                .w_full()
                .h(20.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .child(
                    text("RATING")
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.text_tertiary),
                )
                .child(el().grow(1.0))
                .child(
                    text(format!("{common_rating} / {MAX_RATING}"))
                        .key("multi-rating-value")
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.text_tertiary),
                ),
        )
        .child(batch_rating_row(
            common_rating,
            state.hovered_rating_star,
            theme,
        ))
        .child(section_head("multi-tags-head", "TAGS", theme))
        .child(multi_applied_tags(state, theme))
        .child(batch_tag_row(count, state, theme))
        .child(section_head("multi-actions-head", "ACTIONS", theme))
        .child(actions)
        .child(section_head("multi-folders-head", "FOLDERS", theme))
        .child(inspector_batch::multi_folders_section(state, theme))
        .child(section_head("multi-notes-head", "NOTES", theme))
        .child(inspector_batch::multi_notes_section(state, theme))
        .child(section_head("multi-source-head", "SOURCE", theme))
        .child(inspector_batch::multi_url_section(state, theme))
}

#[path = "inspector_batch.rs"]
mod inspector_batch;

pub(crate) use inspector_batch::MultiMetaSnapshot;

/// Cap on selected ids scanned for their applied tags (one indexed query on selection change).
const MULTI_TAG_SCAN_LIMIT: usize = 5_000;

/// `(selection fingerprint, tags with how many selected items carry them)`.
type MultiTagEntry = Option<(u64, Vec<(TagId, u32)>)>;

/// A worker's answer for the multi-selection tags: `(selection key, generation, tags)`.
pub(crate) type MultiTagDelivery = (u64, u64, Vec<(TagId, u32)>);

thread_local! {
    static MULTI_TAG_CACHE: std::cell::RefCell<MultiTagEntry> =
        const { std::cell::RefCell::new(None) };
    /// Bumped by [`invalidate_multi_tags`], so an answer computed before an edit is dropped.
    static MULTI_TAG_GENERATION: Cell<u64> = const { Cell::new(0) };
    /// The `(selection key, generation)` the worker is computing.
    static MULTI_TAG_PENDING: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
}

/// Forgets the cached multi-selection tags (after a batch edit).
pub(crate) fn invalidate_multi_tags() {
    MULTI_TAG_CACHE.with(|c| *c.borrow_mut() = None);
    MULTI_TAG_GENERATION.with(|g| g.set(g.get().wrapping_add(1)));
    MULTI_TAG_PENDING.with(|p| p.set(None));
}

fn selection_fingerprint(ids: &[ItemId]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ids.len().hash(&mut h);
    for id in ids {
        id.0.hash(&mut h);
    }
    h.finish()
}

/// Tags applied to the selected items, most common first: read from the library (cached per
/// selection), or from the loaded detail record without a library.
///
/// Called while the inspector is built, so the library is never read here: a selection the
/// cache does not know is counted on `multi_tags_worker` (from the warm catalog's tag bitmaps,
/// or the library's persistent read connection) and the UI is woken when it lands. Until then
/// the previous selection's tags stay on screen rather than flashing an empty list. Without a
/// waker (headless, tests) the lookup runs inline.
pub(crate) fn multi_selection_tags(state: &DesktopState) -> Vec<(TagId, u32)> {
    // Huge selections (Ctrl+A on a large library) are never sorted / hashed per frame.
    if state.multi_selection.len() > MULTI_TAG_SCAN_LIMIT {
        return Vec::new();
    }
    let ids = selected_ids(state);
    let Some(lib) = state.live_library.as_ref() else {
        return state
            .selected_item_detail
            .as_ref()
            .filter(|d| state.multi_selection.contains(&d.id))
            .map(|d| {
                d.tags
                    .iter()
                    .filter(|t| !t.suggested)
                    .map(|t| (t.tag_id, 1))
                    .collect()
            })
            .unwrap_or_default();
    };
    // Undo / redo of a batch tag edit changes the answer without changing the selection.
    let key = selection_fingerprint(&ids)
        ^ (state.undo.undo_len() as u64).rotate_left(32)
        ^ (state.undo.can_redo() as u64).rotate_left(48);
    let cached = MULTI_TAG_CACHE.with(|c| c.borrow().clone());
    if let Some((cached_key, tags)) = &cached
        && *cached_key == key
    {
        return tags.clone();
    }
    let generation = MULTI_TAG_GENERATION.with(Cell::get);
    let scan = &ids[..ids.len().min(MULTI_TAG_SCAN_LIMIT)];
    let Some(waker) = state.waker.clone() else {
        let tags = lib.tag_counts_of_items(scan);
        MULTI_TAG_CACHE.with(|c| *c.borrow_mut() = Some((key, tags.clone())));
        return tags;
    };
    let delivered = state
        .multi_tags_inbox
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some((delivered_key, delivered_generation, tags)) = delivered
        && delivered_key == key
        && delivered_generation == generation
    {
        MULTI_TAG_PENDING.with(|p| p.set(None));
        MULTI_TAG_CACHE.with(|c| *c.borrow_mut() = Some((key, tags.clone())));
        return tags;
    }
    if MULTI_TAG_PENDING.with(Cell::get) != Some((key, generation)) {
        MULTI_TAG_PENDING.with(|p| p.set(Some((key, generation))));
        let lib = std::sync::Arc::clone(lib);
        let scan = scan.to_vec();
        let inbox = std::sync::Arc::clone(&state.multi_tags_inbox);
        state.multi_tags_worker.submit(move || {
            let tags = lib.tag_counts_of_items(&scan);
            *inbox.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, generation, tags));
            waker();
        });
    }
    cached.map(|(_, tags)| tags).unwrap_or_default()
}

/// The tags already on the selection as pills, each with a one-click `×` that removes the tag
/// from every selected item (one Undo step).
fn multi_applied_tags(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let total = state.multi_selection.len() as u32;
    if state.multi_selection.len() > MULTI_TAG_SCAN_LIMIT {
        return text(format!(
            "Tags are listed for up to {} selected items",
            format_count(MULTI_TAG_SCAN_LIMIT as u32)
        ))
        .key("multi-tags-too-many")
        .font(TYPE_MICRO)
        .color(theme.text_tertiary);
    }
    let tags = multi_selection_tags(state);
    if tags.is_empty() {
        return text("No tags on the selection yet")
            .key("multi-tags-empty")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary);
    }
    let mut wrap = row().key("multi-tags").w_full().flex_wrap().gap(5.0);
    for (index, (tag_id, count)) in tags.into_iter().take(40).enumerate() {
        let (name, group) = state
            .tag_catalog
            .get(&tag_id)
            .map(|t| (t.name.clone(), t.group.clone()))
            .unwrap_or_else(|| (format!("#{}", tag_id.0), String::new()));
        let pal = theme.info_tag(&name, &group);
        let label = if count >= total {
            name.clone()
        } else {
            format!("{name} · {count}")
        };
        wrap = wrap.child(
            row()
                .key(format!("multi-tag-{index}"))
                .h(25.0)
                .pl(9.0)
                .pr(4.0)
                .gap(4.0)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .fill(pal.fill)
                .border(1.0, pal.border)
                .child(text(label).font(TYPE_TAG).color(pal.ink))
                .child(
                    el().key(format!("multi-tag-remove-{index}"))
                        .size(17.0, 17.0)
                        .radius(4.0)
                        .center()
                        .role("button")
                        .label(format!("Remove {name} from the selection"))
                        .focusable(true)
                        .hover_fill(pal.border.alpha(0.35))
                        .on_press(move |s: &mut DesktopState| {
                            if s.reject_if_item_edit_blocked("remove tags") {
                                return;
                            }
                            let ids = selected_ids(s);
                            if s.apply_items_remove_tag(&ids, tag_id) {
                                invalidate_multi_tags();
                            }
                        })
                        .child(icon(&assets::X_MARK, 10.0).color(pal.ink.alpha(0.75))),
                ),
        );
    }
    wrap
}

/// Inline "add this tag to every selected item" field. It reuses the single-item tag buffer:
/// the single-item tag row is never mounted while several items are selected.
fn batch_tag_row(count: usize, state: &DesktopState, theme: &PhoenixTheme) -> El {
    row()
        .key("multi-add-tag")
        .w_full()
        .h(28.0)
        .px(8.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(icon(&assets::PLUS, 12.0).color(theme.text_tertiary))
        .child(
            text_input(&state.inspector_tag_edit, TYPE_CONTROL)
                .key("multi-tag-input")
                .single_line()
                .max_len(48)
                .h(22.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .label(format!("Add tag to all {count} selected items"))
                .placeholder(
                    format!("Add tag to all {count} items…"),
                    theme.text_tertiary,
                )
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(theme.accent.alpha(0.25))
                .on_edit(|state: &mut DesktopState| &mut state.inspector_tag_edit)
                .on_focus_change(|state: &mut DesktopState, focused: bool, _tx| {
                    state.tag_field_focus(TagFieldTarget::Batch, focused);
                })
                .on_input_change(|state: &mut DesktopState, _tx| {
                    state
                        .inspector_tag_input
                        .clone_from(&state.inspector_tag_edit.text);
                    state.tag_field_typed();
                })
                .on_input_key(|state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx| {
                    state.tag_field_key(ev)
                })
                .on_submit(|state: &mut DesktopState, _tx| batch_add_tag(state)),
        )
}

/// Visual appearance `(glyph, color)` of one rating star at 0-based `index` given the current
/// persisted `rating` and optional 1-based `hovered` star preview.
fn rating_star_visual(
    index: u8,
    rating: u8,
    hovered: Option<u8>,
    theme: &PhoenixTheme,
) -> (&'static rune::Icon, Color) {
    let stars = index + 1;
    let filled = index < rating;
    match hovered {
        Some(hover) => {
            if hover == rating {
                // Hovering the active top star previews clearing on click.
                if filled {
                    (&assets::STAR_FILLED, theme.star.alpha(0.45))
                } else {
                    (&assets::STAR_OUTLINE, theme.text_tertiary)
                }
            } else if stars <= hover {
                // Half-active hover preview for newly illuminated stars; full gold for already-set ones.
                let color = if filled {
                    theme.star
                } else {
                    theme.star.alpha(0.55)
                };
                (&assets::STAR_FILLED, color)
            } else if filled {
                // Dim stars above the hovered target so lowering a rating is obvious before clicking.
                (&assets::STAR_FILLED, theme.star.alpha(0.28))
            } else {
                (&assets::STAR_OUTLINE, theme.text_tertiary)
            }
        }
        None => {
            if filled {
                (&assets::STAR_FILLED, theme.star)
            } else {
                (&assets::STAR_OUTLINE, theme.text_tertiary)
            }
        }
    }
}

/// Batch five-star row: hovering previews stars in a half-active hover state and clicking locks
/// the rating in for every selected item (clicking the highest filled star clears them all).
fn batch_rating_row(rating: u8, hovered: Option<u8>, theme: &PhoenixTheme) -> El {
    let star_els: Vec<El> = (0..MAX_RATING)
        .map(|index| {
            let stars = index + 1;
            let clears = stars == rating;
            let label = if clears {
                format!("Clear rating on every selected item, currently {rating}")
            } else if stars == 1 {
                "Rate every selected item 1 star".to_string()
            } else {
                format!("Rate every selected item {stars} stars")
            };
            let (glyph, color) = rating_star_visual(index, rating, hovered, theme);
            el().key(format!("multi-rating-star-{index}"))
                .size(18.0, 18.0)
                .radius(3.0)
                .center()
                .role("button")
                .label(label)
                .focusable(true)
                .on_hover_change(move |state: &mut DesktopState, over: bool, _tx: &mut Tx| {
                    if over {
                        state.hovered_rating_star = Some(stars);
                    } else if state.hovered_rating_star == Some(stars) {
                        state.hovered_rating_star = None;
                    }
                })
                .on_press(move |state: &mut DesktopState| {
                    state.hovered_rating_star = None;
                    batch_set_rating(state, if clears { 0 } else { stars });
                })
                .child(icon(glyph, 16.0).color(color))
        })
        .collect();

    row()
        .key("multi-rating")
        .w_full()
        .h(22.0)
        .gap(3.0)
        .center_y()
        .on_hover_change(|state: &mut DesktopState, over: bool, _tx: &mut Tx| {
            if !over {
                state.hovered_rating_star = None;
            }
        })
        .children(star_els)
}

/// One full-width 28 pt batch action: glyph and label, tinted when it is destructive.
fn batch_button(
    key: &'static str,
    label: &'static str,
    glyph: &'static rune::Icon,
    theme: &PhoenixTheme,
    destructive: bool,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let ink = if destructive {
        theme.destructive
    } else {
        theme.text_primary
    };
    row()
        .key(key)
        .w_full()
        .h(28.0)
        .px(10.0)
        .gap(ui::GAP_ROW)
        .radius(5.0)
        .center_y()
        .role("button")
        .label(label)
        .focusable(true)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .on_press(on_press)
        .child(icon(glyph, 15.0).color(if destructive {
            theme.destructive
        } else {
            theme.text_secondary
        }))
        .child(text(label).font(TYPE_CONTROL).color(ink))
}

/// Applies `rating` to every selected item: one SQLite transaction, one Undo step, then the
/// in-memory rows.
fn batch_set_rating(state: &mut DesktopState, rating: u8) {
    if state.reject_if_item_edit_blocked("change ratings") {
        return;
    }
    let ids = selected_ids(state);
    let rating = rating.min(MAX_RATING);
    state.apply_items_rating(&ids, rating);
    state.status_toast = Some(if rating == 0 {
        format!("Cleared the rating on {} items", ids.len())
    } else {
        format!("Rated {} items {rating}★", ids.len())
    });
}

/// Favourites (or unfavourites) every selected item in one SQLite transaction.
fn batch_set_favourite(state: &mut DesktopState, favourite: bool) {
    if state.reject_if_item_edit_blocked("change favorites") {
        return;
    }
    let ids = selected_ids(state);
    state.apply_items_favourite(&ids, favourite);
    state.status_toast = Some(if favourite {
        format!("Favorited {} items", ids.len())
    } else {
        format!("Removed {} items from favorites", ids.len())
    });
}

/// Adds the tag typed in the batch field to every selected item (one transaction), then clears
/// the field.
pub(crate) fn batch_add_tag(state: &mut DesktopState) {
    invalidate_multi_tags();
    let name = state.inspector_tag_input.trim().to_string();
    let ids = selected_ids(state);
    if name.is_empty() || ids.is_empty() {
        return;
    }
    if state.reject_if_item_edit_blocked("add tags") {
        return;
    }
    if state.apply_items_add_tag(&ids, &name).is_none() {
        return;
    }
    state.inspector_tag_edit = TextEdit::default();
    state.inspector_tag_input.clear();
    state.refresh_tag_popup_cache();
    state.status_toast = Some(format!("Added tag “{name}” to {} items", ids.len()));
}

/// Moves every selected item to the Suzaku Trash. The library marks them in one transaction; the
/// per-item bookkeeping (window rows, counters, selection) then runs without touching the DB
/// again. Source files are never deleted.
fn batch_trash(state: &mut DesktopState) {
    if state.reject_if_item_edit_blocked("move items to the Trash") {
        return;
    }
    let ids = selected_ids(state);
    if state.apply_items_trash(&ids) {
        state.status_toast = Some(format!(
            "Moved {} items to Suzaku Trash (source files untouched)",
            ids.len()
        ));
    }
}

/// Opens the viewer in side-by-side compare mode for exactly two selected items.
fn open_compare(state: &mut DesktopState) {
    let ids = selected_ids(state);
    if ids.len() != 2 {
        return;
    }
    let primary = state
        .selected_item
        .filter(|id| ids.contains(id))
        .unwrap_or(ids[0]);
    let other = if primary == ids[0] { ids[1] } else { ids[0] };
    state.select_single(primary);
    state.viewer_compare_item = Some(other);
    state.viewer_open = true;
    state.status_toast = Some("Comparing 2 items side by side".to_string());
}

/// Single-item stack: preview + colour bar, file header, property table, the native histogram and
/// embedded metadata, notes/source, tags and the similar strip.
fn item_panel(
    item: &Item,
    state: &DesktopState,
    theme: &PhoenixTheme,
    catalog: TagCatalogRef<'_>,
    inner_w: f32,
) -> Vec<El> {
    let extra = state.inspector_extra.as_ref();
    let is_image = matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage);
    // In interactive mode (`waker.is_some()`), histogram & embedded metadata are computed off
    // the UI thread by the detail worker and attached to `extra` (never touching disk or
    // decoding full-res originals during `view()`). Headless snapshot tests keep inline fallback.
    let headless_path = (is_image && state.waker.is_none())
        .then(|| {
            extra
                .and_then(|e| e.original_path.clone())
                .or_else(|| state.item_original_path(item.id))
        })
        .flatten();
    let histogram = extra.and_then(|e| e.histogram.clone()).or_else(|| {
        if state.waker.is_none() {
            assets::compute_histogram(headless_path.as_deref()?)
        } else {
            extra
                .and_then(|e| e.original_path.as_deref())
                .and_then(assets::compute_histogram_cached)
        }
    });
    let camera_exif = extra.and_then(|e| e.camera_exif.clone()).or_else(|| {
        if state.waker.is_none() {
            headless_path.as_deref().and_then(assets::read_camera_exif)
        } else {
            extra
                .and_then(|e| e.original_path.as_deref())
                .and_then(assets::read_camera_exif_cached)
        }
    });
    let metadata: Vec<(String, String)> =
        if let Some(extra) = extra.filter(|e| !e.embedded_metadata.is_empty()) {
            extra.embedded_metadata.clone()
        } else if state.waker.is_none() {
            headless_path
                .as_deref()
                .map(assets::read_embedded_metadata)
                .unwrap_or_default()
        } else {
            extra
                .and_then(|e| e.original_path.as_deref())
                .and_then(assets::read_embedded_metadata_cached)
                .unwrap_or_default()
        };

    let mut sections = Vec::new();
    // When the Docked Viewer sidebar or Detached Viewer window is open alongside Info, omit the
    // redundant preview image frame (keeping the clickable palette bar right at the top).
    if (state.viewer_pane_open || state.viewer_detached) && !state.viewer_open {
        if !item.palettes.is_empty() {
            sections.push(color_bar(item, state, theme));
        }
    } else {
        sections.push(preview_card(item, extra, state, theme, inner_w));
    }
    sections.push(name_meta_card(item, state, extra, theme));
    sections.push(tags_section(item, extra, state, theme, catalog, inner_w));
    sections.push(editor_section(item, state, theme));
    sections.push(crate::comments_ui::inspector_section(item, state, theme));
    if crate::library::LiveLibrary::is_ocr_eligible_item(item.kind, &item.ext) {
        sections.push(ocr_section(item, extra, state, theme));
    }
    sections.push(details_section(item, extra, state, theme));
    if let Some(section) = histogram_section_bins(histogram.as_ref(), state, theme) {
        sections.push(section);
    }
    if is_image && crate::plugins::is_plugin_enabled(state, crate::autotagger::PLUGIN_ID) {
        sections.push(auto_tagger_card(item, state, theme));
    }
    if let Some(section) = camera_exif
        .as_ref()
        .and_then(|exif| camera_exif_section(exif, theme))
    {
        sections.push(section);
    }
    if let Some(section) = metadata_section_entries(&metadata, theme) {
        sections.push(section);
    }
    if let Some(extra) = extra.filter(|extra| !extra.similar_paths.is_empty()) {
        sections.push(similar_section(item.id, extra, state.waker.clone(), theme));
    }
    let has_prompt = metadata
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("prompt") || k.eq_ignore_ascii_case("parameters"));
    if let Some(section) = plugin_panel_section(state, theme, has_prompt) {
        sections.push(section);
    }
    sections
}

/// Enabled plugin actions contributed to the Inspector (`PluginCapability::InspectorPanel`):
/// `(plugin id, action id, label)`.
pub(crate) fn inspector_plugin_actions(state: &DesktopState) -> Vec<(String, String, String)> {
    crate::plugins::discover_plugins()
        .iter()
        .filter(|p| {
            p.capabilities
                .contains(&crate::plugins::PluginCapability::InspectorPanel)
                && crate::plugins::enabled(state, p)
        })
        .flat_map(|p| {
            p.actions
                .iter()
                .map(move |a| (p.id.clone(), a.id.clone(), a.label.clone()))
        })
        .collect()
}

/// PLUGINS: one compact button per enabled Inspector-panel plugin action.
fn plugin_panel_section(
    state: &DesktopState,
    theme: &PhoenixTheme,
    has_prompt: bool,
) -> Option<El> {
    let mut actions = inspector_plugin_actions(state);
    actions.retain(|(id, _, _)| id != crate::prompt_tags::PLUGIN_ID || has_prompt);
    if actions.is_empty() {
        return None;
    }
    let mut list = col()
        .key("inspector-plugins")
        .w_full()
        .gap(4.0)
        .child(section_head("inspector-plugins-head", "PLUGINS", theme));
    for (index, (plugin_id, action_id, label)) in actions.into_iter().enumerate() {
        let prompt = plugin_id == crate::prompt_tags::PLUGIN_ID;
        list = list.child(
            row()
                .key(format!("inspector-plugin-{index}"))
                .w_full()
                .h(28.0)
                .px(9.0)
                .gap(7.0)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .role("button")
                .label(label.clone())
                .focusable(true)
                .press_scale(0.97)
                .fill(theme.surface)
                .hover_fill(theme.hover)
                .border(1.0, theme.border)
                .child(icon(&assets::PUZZLE, 13.0).color(theme.text_tertiary))
                .child(
                    text(label)
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .on_press(move |s: &mut DesktopState| {
                    let result = crate::plugins::run_plugin_action(s, &plugin_id, &action_id);
                    s.status_toast = Some(match result {
                        Ok(msg) => msg,
                        Err(err) => err,
                    });
                }),
        );
        if prompt {
            list = list.child(text("Preview words from the positive generation prompt. Nothing is saved until you choose.")
                .font(TYPE_META).color(theme.text_tertiary).w_full().wrap());
        }
    }
    Some(list)
}

/// Collapsible on-device OCR text section for still images: shows extracted text, a one-click
/// copy button, and a manual re-run OCR button (honouring Read-Only Mode).
fn ocr_section(
    item: &Item,
    extra: Option<&InspectorExtraMeta>,
    state: &DesktopState,
    theme: &PhoenixTheme,
) -> El {
    const OCR_BOX_COLLAPSED_MAX_H: f32 = 160.0;
    const OCR_BOX_EXPANDED_MAX_H: f32 = 420.0;
    const OCR_LONG_TEXT_CHARS: usize = 220;
    const OCR_LONG_TEXT_LINES: usize = 6;

    let item_id = item.id;
    let collapsed = state.inspector_ocr_collapsed;
    let running = state.ocr_running_item == Some(item_id);
    let any_running = state.ocr_running_item.is_some();
    let ocr_text = extra
        .and_then(|e| e.ocr_text.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let indexed = extra.is_some_and(|e| e.ocr_indexed);
    let status = state.ocr_backfill_status();
    let status_badge = if running {
        "Scanning…".to_string()
    } else if let Some(ref txt) = ocr_text {
        let chars = txt.chars().count();
        format!("{chars} chars")
    } else if indexed {
        "No text".to_string()
    } else if state.is_read_only() {
        "Read-only".to_string()
    } else if !status.probed {
        "Checking…".to_string()
    } else if !status.available {
        "Unavailable".to_string()
    } else if !status.enabled || status.paused {
        "Paused".to_string()
    } else {
        "Pending".to_string()
    };

    let caret = if collapsed {
        &assets::CARET_RIGHT
    } else {
        &assets::CARET_DOWN
    };
    let head = row()
        .key("inspector-ocr-toggle")
        .w_full()
        .h(22.0)
        .gap(5.0)
        .center_y()
        .role("button")
        .label("Toggle Image text (OCR) section")
        .focusable(true)
        .child(icon(caret, 11.0).color(theme.text_tertiary))
        .child(
            text("IMAGE TEXT (OCR)")
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_tertiary),
        )
        .child(el().grow(1.0))
        .child(
            text(status_badge)
                .key("inspector-ocr-status")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        )
        .on_press(|s: &mut DesktopState| {
            s.inspector_ocr_collapsed = !s.inspector_ocr_collapsed;
        });

    let mut section = col().key("inspector-ocr").w_full().gap(6.0).child(head);

    if collapsed {
        return section;
    }

    let is_long_text = ocr_text.as_deref().is_some_and(|t| {
        t.chars().count() > OCR_LONG_TEXT_CHARS || t.lines().count() > OCR_LONG_TEXT_LINES
    });
    let expanded_box = state.inspector_ocr_expanded_item == Some(item_id);

    let body = if let Some(ref txt) = ocr_text {
        let mut box_el = col()
            .key("inspector-ocr-box")
            .w_full()
            .px(8.0)
            .py(6.0)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .fill(theme.surface)
            .border(1.0, theme.border)
            .child(
                text(txt.clone())
                    .key("inspector-ocr-text")
                    .font(TYPE_META)
                    .color(theme.text_primary)
                    .w_full()
                    .wrap(),
            );
        if is_long_text {
            let approx_lines: usize = txt.lines().map(|l| (l.chars().count() / 32) + 1).sum();
            let expanded_h = (approx_lines as f32 * 16.0 + 16.0)
                .clamp(OCR_BOX_COLLAPSED_MAX_H + 40.0, OCR_BOX_EXPANDED_MAX_H);
            let box_h = if expanded_box {
                expanded_h
            } else {
                OCR_BOX_COLLAPSED_MAX_H
            };
            let scroll_bar = ScrollBarStyle::native(
                theme.text_tertiary.alpha(0.45),
                theme.text_secondary.alpha(0.80),
            )
            .inside();
            box_el = box_el
                .h(box_h)
                .max_h(box_h)
                .scroll(ScrollSpec::default())
                .scroll_bar_styled(scroll_bar);
        } else {
            box_el = box_el.max_h(OCR_BOX_COLLAPSED_MAX_H);
        }
        box_el
    } else {
        let show_settings_link = !running
            && !indexed
            && !state.is_read_only()
            && status.probed
            && (!status.available || !status.enabled || status.paused);
        let empty_msg = if running {
            "Extracting text on this device…"
        } else if indexed {
            "No visible text detected in this image."
        } else if state.is_read_only() {
            "Text recognition requires a writable library."
        } else if !status.probed {
            "Checking local OCR engine…"
        } else if !status.available {
            "Local OCR engine unavailable on this system."
        } else if !status.enabled || status.paused {
            "Automatic text recognition is paused."
        } else {
            "Queued for background on-device OCR."
        };
        let msg = text(empty_msg)
            .key("inspector-ocr-empty")
            .font(TYPE_META)
            .color(theme.text_tertiary)
            .w_full()
            .wrap();
        if show_settings_link {
            col().w_full().gap(6.0).child(msg).child(
                row()
                    .key("inspector-ocr-open-settings")
                    .h(26.0)
                    .px(8.0)
                    .gap(5.0)
                    .center_y()
                    .radius(ui::RADIUS_SMALL)
                    .continuous_corners()
                    .role("button")
                    .label("Open OCR Settings")
                    .help("Open Settings → AI Models → Local to configure OCR")
                    .focusable(true)
                    .press_scale(0.97)
                    .fill(theme.ctl)
                    .hover_fill(theme.ctl_strong)
                    .border(1.0, theme.border)
                    .child(icon(&assets::SETTINGS_GEAR, 12.0).color(theme.text_secondary))
                    .child(
                        text("Open OCR Settings")
                            .font(TYPE_MICRO_CONTROL)
                            .color(theme.text_primary),
                    )
                    .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                        crate::viewer::leave_for_panel(s, tx);
                        s.open_ocr_settings();
                    }),
            )
        } else {
            msg
        }
    };

    let mut actions = row()
        .key("inspector-ocr-actions")
        .w_full()
        .flex_wrap()
        .gap(6.0);
    if let Some(copy_payload) = ocr_text {
        actions = actions.child(
            row()
                .key("inspector-ocr-copy")
                .h(26.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .role("button")
                .label("Copy image text")
                .focusable(true)
                .press_scale(0.97)
                .fill(theme.surface)
                .hover_fill(theme.hover)
                .border(1.0, theme.border)
                .child(icon(&assets::COPY, 12.0).color(theme.text_secondary))
                .child(
                    text("Copy text")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_primary),
                )
                .on_press(move |s: &mut DesktopState, tx: &mut Tx| {
                    tx.copy(copy_payload.clone());
                    s.status_toast = Some("Copied image text".to_string());
                }),
        );
    }

    if is_long_text {
        let expand_label = if expanded_box {
            "Show less"
        } else {
            "Show more"
        };
        let expand_caret = if expanded_box {
            &assets::CARET_UP
        } else {
            &assets::CARET_DOWN
        };
        actions = actions.child(
            row()
                .key("inspector-ocr-expand-toggle")
                .h(26.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .role("button")
                .label(expand_label)
                .focusable(true)
                .press_scale(0.97)
                .fill(theme.surface)
                .hover_fill(theme.hover)
                .border(1.0, theme.border)
                .child(icon(expand_caret, 11.0).color(theme.text_secondary))
                .child(
                    text(expand_label)
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_primary),
                )
                .on_press(move |s: &mut DesktopState| {
                    s.inspector_ocr_expanded_item =
                        if s.inspector_ocr_expanded_item == Some(item_id) {
                            None
                        } else {
                            Some(item_id)
                        };
                }),
        );
    }

    let rerun_blocked_reason = if any_running {
        Some("An OCR scan is already running.")
    } else if state.is_locked() {
        Some("Unlock the library to run OCR.")
    } else if state.is_read_only() {
        Some("Read-Only Mode is active. Disable Read-Only Mode in Settings to run OCR.")
    } else if !status.available {
        Some("Local OCR engine is unavailable. Open OCR Settings for setup details.")
    } else {
        None
    };
    let rerun_disabled = rerun_blocked_reason.is_some();
    let rerun_label = if running { "Scanning…" } else { "Re-run OCR" };
    let rerun_base = row()
        .key("inspector-ocr-rerun")
        .h(26.0)
        .px(8.0)
        .gap(5.0)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .role("button")
        .label(rerun_label)
        .help(rerun_blocked_reason.unwrap_or("Re-run on-device OCR for this image"))
        .disabled(rerun_disabled)
        .focusable(!rerun_disabled)
        .border(1.0, theme.border)
        .child(icon(&assets::REFRESH, 12.0).color(if rerun_disabled {
            theme.text_tertiary
        } else {
            theme.text_secondary
        }))
        .child(
            text(rerun_label)
                .font(TYPE_MICRO_CONTROL)
                .color(if rerun_disabled {
                    theme.text_tertiary
                } else {
                    theme.text_primary
                }),
        );
    let rerun_btn = if rerun_disabled {
        rerun_base.fill(theme.ctl).opacity(0.55)
    } else {
        rerun_base
            .press_scale(0.97)
            .fill(theme.surface)
            .hover_fill(theme.hover)
            .on_press(move |s: &mut DesktopState| {
                s.rerun_item_ocr(item_id);
            })
    };
    actions = actions.child(rerun_btn);

    section = section.child(body).child(actions);
    section
}

// ── Preview + proportional colour bar ───────────────────────────────────────────────────────

/// Clean preview frame with the photo letterboxed at its own aspect ratio, a compact format
/// badge, an expand button and — directly beneath it — the Eagle-style proportional colour bar.
fn preview_card(
    item: &Item,
    extra: Option<&InspectorExtraMeta>,
    state: &DesktopState,
    theme: &PhoenixTheme,
    inner_w: f32,
) -> El {
    let pixels = state
        .item_media_paths
        .get(&item.id)
        .and_then(|(path, variant)| {
            if *variant == 0 {
                if let Some(edited) = crate::viewer::edit::edited_tile(state, item.id, path) {
                    edited
                } else if let Some(cached) = assets::load_cover_cached(path) {
                    Some(cached)
                } else if assets::is_tile_backed_off(path) {
                    None
                } else {
                    assets::load_tile_async(path, state.waker.clone())
                }
            } else {
                assets::load_framed_pixels(path, *variant)
            }
        })
        .or_else(|| {
            extra
                .and_then(|e| e.thumb_path.as_deref())
                .filter(|p| !assets::is_tile_backed_off(p))
                .and_then(|p| assets::load_tile_async(p, state.waker.clone()))
        })
        .or_else(|| {
            matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage)
                .then(|| extra.and_then(|e| e.original_path.as_deref()))
                .flatten()
                .filter(|p| !assets::is_tile_backed_off(p))
                .and_then(|p| assets::load_tile_async(p, state.waker.clone()))
        });

    let item_id = item.id;
    // Nothing to decode (no path, or every candidate backed off): a compact banner instead of
    // a tall empty frame. A preview still loading keeps its full frame so it doesn't jump.
    let missing = pixels.is_none() && !has_preview_candidate(item, extra, state);
    // Reserve room for the rating and tags even beside a tall portrait.
    let preview_h = if missing {
        MISSING_PREVIEW_HEIGHT
    } else if item.width > 0 && item.height > 0 {
        // The preview shows the item's non-destructive edit, so it takes the edited shape.
        let (shown_w, shown_h) = state
            .item_edits
            .get(&item.id)
            .map_or((item.width, item.height), |edit| {
                edit.output_size(item.width, item.height)
            });
        let ratio = shown_h as f32 / shown_w.max(1) as f32;
        (inner_w * ratio).clamp(148.0, 232.0)
    } else {
        196.0
    };
    let mut frame = el()
        .key("stage")
        .w_full()
        .h(preview_h)
        .radius(10.0)
        .continuous_corners()
        .clip_rounded(10.0)
        .fill(theme.card)
        .border_gradient(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(0, 0, 0, 0.10)
            },
            theme.border,
        );

    match &pixels {
        Some(pixels) => {
            frame = frame.child(
                el().key("stage-image")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .pixels_fit(pixels, SurfaceFit::Fit),
            );
        }
        None if missing => {
            frame = frame.child(
                row()
                    .key("stage-center")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .center()
                    .child(monogram_compact(item, theme)),
            );
        }
        None => {
            frame = frame.child(
                row()
                    .key("stage-center")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .center()
                    .child(monogram(item, theme)),
            );
        }
    }

    // Inside a viewer (lightbox inspector) the viewer's own transport owns playback.
    if item.kind == MediaKind::Video && !state.any_viewer_open() {
        let live = inspector_player_for(item_id);
        let playing = live
            .as_ref()
            .is_some_and(|(_, st, p)| *p && !matches!(st, PlayerState::Failed(_)));
        // The video surface sits over the poster thumbnail, which shows through while the clip
        // loads; an undecodable codec keeps just the poster.
        if let Some((player, st, _)) = &live
            && !matches!(st, PlayerState::Failed(_))
        {
            frame = frame.child(
                el().key("inspector-video")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .video(player, SurfaceFit::Fit),
            );
        }
        frame = frame.child(inspector_video_bar(
            item_id,
            playing,
            inspector_video_muted(state),
            theme,
        ));
    }

    frame = frame
        .child(
            el().key("fmt-badge")
                .pin(Some(8.0), Some(8.0), None, None)
                .h(18.0)
                .px(6.0)
                .radius(4.0)
                .center()
                .fill(theme.scrim)
                .child(
                    text(item.ext.to_uppercase())
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.on_scrim),
                ),
        )
        .child(
            el().key("inspector-expand")
                .pin(None, Some(8.0), Some(8.0), None)
                .size(26.0, 26.0)
                .radius(5.0)
                .center()
                .role("button")
                .label("Open viewer")
                .focusable(true)
                .fill(theme.scrim)
                .hover_fill(theme.hover)
                .on_press(move |state: &mut DesktopState| state.open_viewer_pointer(item_id))
                .child(icon(&assets::EXPAND, 15.0).color(theme.on_scrim)),
        );

    let mut section = col().key("preview").w_full().child(frame);
    if !item.palettes.is_empty() {
        section = section.child(color_bar(item, state, theme).mt(8.0));
    }
    if !state.trash_view && item.kind != MediaKind::Image {
        let is_video = item.kind == MediaKind::Video;
        let set_label = if is_video {
            "Set Cover…"
        } else {
            "Set Thumbnail…"
        };
        let reset_label = if is_video {
            "Restore Cover"
        } else {
            "Reset Thumbnail"
        };
        let thumb_btn = |key: &'static str, label: &'static str, tooltip: &'static str| {
            row()
                .key(key)
                .grow(1.0)
                .min_w(0.0)
                .h(24.0)
                .px(8.0)
                .center()
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .role("button")
                .label(tooltip)
                .help(tooltip)
                .focusable(true)
                .press_scale(0.97)
                .fill(theme.surface)
                .hover_fill(theme.hover)
                .border(1.0, theme.border)
                .child(
                    text(label)
                        .font(TYPE_MICRO)
                        .color(theme.text_secondary)
                        .truncate(),
                )
        };
        section = section.child(
            row()
                .key("inspector-thumb-actions")
                .w_full()
                .mt(8.0)
                .gap(6.0)
                .child(
                    thumb_btn(
                        "inspector-set-thumbnail",
                        set_label,
                        "Set Custom Thumbnail…",
                    )
                    .on_press(move |s: &mut DesktopState, tx: &mut Tx| {
                        s.pick_custom_thumbnail(item_id, tx);
                    }),
                )
                .child(
                    thumb_btn(
                        "inspector-reset-thumbnail",
                        reset_label,
                        "Reset Thumbnail / Restore Original Cover",
                    )
                    .on_press(move |s: &mut DesktopState| {
                        s.reset_custom_thumbnail(item_id);
                    }),
                ),
        );
    }
    section
}

/// Whether any preview source could still decode for `item` (a known path that is not
/// backed off after a failed decode).
fn has_preview_candidate(
    item: &Item,
    extra: Option<&InspectorExtraMeta>,
    state: &DesktopState,
) -> bool {
    let usable = |p: &std::path::Path| !assets::is_tile_backed_off(p);
    state
        .item_media_paths
        .get(&item.id)
        .is_some_and(|(p, variant)| *variant != 0 || usable(p))
        || extra
            .and_then(|e| e.thumb_path.as_deref())
            .is_some_and(usable)
        || (matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage)
            && extra
                .and_then(|e| e.original_path.as_deref())
                .is_some_and(usable))
}

/// One-line format glyph for the compact missing-preview banner.
fn monogram_compact(item: &Item, theme: &PhoenixTheme) -> El {
    let label = if item.ext.is_empty() {
        kind_label(item.kind).to_uppercase()
    } else {
        item.ext.to_uppercase()
    };
    row()
        .key("stage-monogram")
        .gap(ui::GAP_ROW)
        .center_y()
        .child(icon(format_icon(item.kind, &item.ext), 22.0).color(theme.text_tertiary))
        .child(
            text(label)
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_secondary),
        )
        .child(
            text("No preview")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        )
}

/// `#RRGGBB` of a swatch, upper-case, for the clipboard.
pub(crate) fn swatch_hex(swatch: &ColorSwatch) -> String {
    format!("#{:02X}{:02X}{:02X}", swatch.r, swatch.g, swatch.b)
}

/// The format glyph for an item with no decoded preview: a file-type icon with the extension
/// beneath it, so a PDF, a song or a video never shows a blank box.
pub(crate) fn format_icon(kind: MediaKind, ext: &str) -> &'static rune::Icon {
    let ext = ext.to_ascii_lowercase();
    match kind {
        MediaKind::Video => &assets::FILE_VIDEO,
        MediaKind::Image | MediaKind::AnimatedImage => &assets::IMAGE_OUTLINE,
        MediaKind::Other => match ext.as_str() {
            "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus" | "wma" => &assets::FILE_AUDIO,
            "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" | "wmv" => &assets::FILE_VIDEO,
            "pdf" | "doc" | "docx" | "txt" | "md" | "rtf" | "odt" | "xls" | "xlsx" | "ppt"
            | "pptx" | "epub" => &assets::FILE_DOC,
            _ => &assets::FILE_GENERIC,
        },
    }
}

/// Muted format glyph shown in place of the decoded thumbnail.
fn monogram(item: &Item, theme: &PhoenixTheme) -> El {
    let label = if item.ext.is_empty() {
        kind_label(item.kind).to_uppercase()
    } else {
        item.ext.to_uppercase()
    };
    col()
        .key("stage-monogram")
        .gap(ui::GAP_INLINE)
        .items_center()
        .child(icon(format_icon(item.kind, &item.ext), 34.0).color(theme.text_tertiary))
        .child(
            text(label)
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_secondary),
        )
}

/// Eagle-inspired tactile color swatch capsule (`16×16` circular dots inside a sculpted capsule):
/// - Left-click toggles filtering the library by that color's OKLab bin (active dot wears a ring).
/// - Right-click copies `#RRGGBB` directly to the clipboard.
fn color_bar(item: &Item, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut capsule = row()
        .key("palette-strip")
        .h(30.0)
        .px(9.0)
        .gap(5.5)
        .center_y()
        .radius(15.0)
        .continuous_corners()
        .fill(theme.card)
        .border(1.0, theme.border);
    for (index, swatch) in item.palettes.iter().take(9).enumerate() {
        let oklab_bin = swatch.oklab_bin;
        let active = state.filter.oklab_bins.contains(&oklab_bin);
        let hex = swatch_hex(swatch);
        let copy_hex = hex.clone();
        let filter_hex = hex.clone();
        let color = swatch_color(swatch);
        let mut dot = el()
            .key(format!("palette-swatch-{index}"))
            .size(16.0, 16.0)
            .radius(ui::RADIUS_CONTROL)
            .fill(color)
            .hover_brightness(1.14)
            .press_scale(0.92)
            .border(
                if active { 2.0 } else { 1.0 },
                if active {
                    theme.on_scrim
                } else {
                    theme.img_outline
                },
            )
            .role("button")
            .label(swatch_label(swatch))
            .help(format!(
                "{hex} · {:.0}% — Click to filter · Right-click to copy",
                (swatch.ratio * if swatch.ratio <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0)
            ))
            .focusable(true)
            .checked(active)
            .on_press(move |state: &mut DesktopState| {
                let was_active = state.filter.oklab_bins.contains(&oklab_bin);
                toggle_color_filter(state, oklab_bin);
                if was_active {
                    state.clear_matching_toast_filter(crate::state::ToastFilterLink::ColorBin(
                        oklab_bin,
                    ));
                    state.status_toast = Some(format!("Cleared color filter {filter_hex}"));
                } else {
                    state.status_toast_filter =
                        Some(crate::state::ToastFilterLink::ColorBin(oklab_bin));
                    state.status_toast =
                        Some(format!("Filtering by {filter_hex} · Click × to clear"));
                }
            })
            .on_secondary_press(move |state: &mut DesktopState, _pt, tx: &mut Tx| {
                tx.copy(copy_hex.clone());
                state.status_toast = Some(format!("Copied {copy_hex}"));
            });
        if active {
            dot = dot.shadow(0.0, 8.0, color.alpha(0.65));
        }
        capsule = capsule.child(dot);
    }
    row().w_full().justify_center().child(capsule)
}

/// Each swatch's share of the bar as a flex grow factor. Shares are normalised so the segments
/// always fill the bar edge to edge; a palette with no measurable ratio splits evenly.
#[cfg(test)]
fn palette_shares(ratios: &[f32]) -> Vec<f32> {
    if ratios.is_empty() {
        return Vec::new();
    }
    let clamped: Vec<f32> = ratios
        .iter()
        .map(|ratio| {
            if ratio.is_finite() {
                ratio.max(0.0)
            } else {
                0.0
            }
        })
        .collect();
    let sum: f32 = clamped.iter().sum();
    let even = 1.0 / clamped.len() as f32;
    clamped
        .iter()
        .map(|ratio| {
            let share = if sum > 0.0 { ratio / sum } else { even };
            // CSS flex leaves free space when the grow factors sum to less than one, so the
            // normalised shares are scaled up to keep the bar fully covered.
            share * 1000.0
        })
        .collect()
}

fn swatch_color(swatch: &ColorSwatch) -> Color {
    rgba(swatch.r, swatch.g, swatch.b, 1.0)
}

/// `Filter by #d9d7d4, 34%`: the accessible name and tooltip of one colour segment.
fn swatch_label(swatch: &ColorSwatch) -> String {
    format!(
        "Filter by #{:02x}{:02x}{:02x}, {:.0}%",
        swatch.r,
        swatch.g,
        swatch.b,
        swatch.ratio * 100.0
    )
}

/// Toggles one dominant-colour bin in the query's colour filter and re-runs the live query.
fn toggle_color_filter(state: &mut DesktopState, oklab_bin: u8) {
    if let Some(index) = state
        .filter
        .oklab_bins
        .iter()
        .position(|bin| *bin == oklab_bin)
    {
        state.filter.oklab_bins.remove(index);
    } else {
        state.filter.oklab_bins.push(oklab_bin);
    }
    state.refresh_live_query();
}

// ── File header ─────────────────────────────────────────────────────────────────────────────

/// Filename (click to rename inline, or press F2), the one-line spec strip and the compact
/// five-star rating with its content-rating pill.
fn name_meta_card(
    item: &Item,
    state: &DesktopState,
    extra: Option<&InspectorExtraMeta>,
    theme: &PhoenixTheme,
) -> El {
    let name: El = if state.inspector_editing_name {
        name_field(item, state, theme)
    } else {
        el().key("meta-name-button")
            .w_full()
            .h(24.0)
            .role("button")
            .label("Rename item")
            .focusable(true)
            .on_press(toggle_name_editing)
            .child(
                text(&item.name)
                    .key("meta-name")
                    .font(TYPE_TITLE)
                    .color(theme.text_primary)
                    .truncate(),
            )
    };

    col()
        .key("meta-card")
        .w_full()
        .child(name)
        .child(
            text(meta_line(item, extra))
                .key("meta-line")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .mt(2.0),
        )
        .child(rating_row(item, state.hovered_rating_star, theme).mt(4.0))
}

/// Inline rename field: Enter commits through `apply_item_rename`, Escape cancels, and the bound
/// `inspector_name_edit` model keeps the caret while typing.
fn name_field(item: &Item, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let item_id = item.id;
    text_input(&state.inspector_name_edit, TYPE_TITLE)
        .key("inspector-name-edit")
        .single_line()
        .max_len(180)
        .h(24.0)
        .w_full()
        .min_w(0.0)
        .align_y(Align::Center)
        .fill(Color::TRANSPARENT)
        .focusable(true)
        .label("Item name")
        .placeholder("Untitled", theme.text_tertiary)
        .color(theme.text_primary)
        .caret_color(theme.accent)
        .selection_color(theme.accent.alpha(0.25))
        .on_edit(|state: &mut DesktopState| &mut state.inspector_name_edit)
        .on_input_change(|state: &mut DesktopState, _tx| {
            state
                .inspector_name_input
                .clone_from(&state.inspector_name_edit.text);
        })
        .on_submit(move |state: &mut DesktopState, _tx| {
            let name = state.inspector_name_input.clone();
            state.inspector_editing_name = false;
            if name_changed(state, item_id, &name)
                && state.reject_if_item_edit_blocked("rename items")
            {
                return;
            }
            state.apply_item_rename(item_id, name);
        })
        .on_focus_change(move |state: &mut DesktopState, focused: bool, _tx| {
            // Clicking away saves the typed name, as an in-place rename field does elsewhere;
            // Enter already cleared the editing flag, so its commit is not repeated.
            if !focused && state.inspector_editing_name {
                state.inspector_editing_name = false;
                let name = state.inspector_name_input.clone();
                if name_changed(state, item_id, &name)
                    && state.reject_if_item_edit_blocked("rename items")
                {
                    return;
                }
                state.apply_item_rename(item_id, name);
            }
        })
        .on_input_key(name_field_key)
}

/// Whether `name` differs from `item_id`'s current name (an unchanged commit never toasts).
fn name_changed(state: &DesktopState, item_id: ItemId, name: &str) -> bool {
    state
        .selected_item_detail
        .as_ref()
        .filter(|item| item.id == item_id)
        .is_none_or(|item| item.name.trim() != name.trim())
}

/// Escape leaves the rename field without saving; every other key is handled by the field.
fn name_field_key(state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return false;
    }
    match &ev.key {
        Key::Escape => {
            state.inspector_editing_name = false;
            true
        }
        _ => false,
    }
}

/// F2 / a click on the filename toggles the inline rename field; opening it focuses the field so
/// the caret is live and typing goes straight into the name.
fn toggle_name_editing(state: &mut DesktopState, tx: &mut Tx) {
    state.inspector_editing_name = !state.inspector_editing_name;
    if state.inspector_editing_name {
        let name = state.inspector_name_input.clone();
        state.inspector_name_edit.replace_text(name);
        tx.focus_when_shown("inspector-name-edit", false);
    }
}

/// The line under the name: the format (`PNG · Image`). Dimensions, size, duration and date
/// live once, in PROPERTIES; the rating once, as the stars beside it.
fn meta_line(item: &Item, _extra: Option<&InspectorExtraMeta>) -> String {
    format_value(item)
}

fn format_value(item: &Item) -> String {
    if item.ext.is_empty() {
        kind_label(item.kind).to_string()
    } else {
        format!("{} · {}", item.ext.to_uppercase(), kind_label(item.kind))
    }
}

/// Human-readable byte size, e.g. `15.6 MB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `mm:ss` playback duration.
fn format_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Compact inline rating row: five crisp stars and the content-rating pill on the right.
/// Hovering previews stars in a half-active hover state and clicking locks the rating in
/// (clicking the highest filled star clears it). Every click persists through `apply_item_rating`.
fn rating_row(item: &Item, hovered: Option<u8>, theme: &PhoenixTheme) -> El {
    let rating = item.rating;
    let item_id = item.id;
    let star_els = (0..MAX_RATING).map(move |index| {
        let stars = index + 1;
        let clears = stars == rating;
        let label = if clears {
            format!("Clear rating, currently {rating}")
        } else if stars == 1 {
            "Rate 1 star".to_string()
        } else {
            format!("Rate {stars} stars")
        };
        let (glyph, color) = rating_star_visual(index, rating, hovered, theme);
        el().key(format!("rating-star-{index}"))
            .size(18.0, 18.0)
            .radius(3.0)
            .center()
            .role("button")
            .label(label)
            .focusable(true)
            .on_hover_change(move |state: &mut DesktopState, over: bool, _tx: &mut Tx| {
                if over {
                    state.hovered_rating_star = Some(stars);
                } else if state.hovered_rating_star == Some(stars) {
                    state.hovered_rating_star = None;
                }
            })
            .on_press(move |state: &mut DesktopState| {
                state.hovered_rating_star = None;
                set_rating(state, item_id, if clears { 0 } else { stars })
            })
            .child(icon(glyph, 16.0).color(color))
    });

    row()
        .key("meta-rating")
        .w_full()
        .h(22.0)
        .gap(3.0)
        .center_y()
        .child(
            row()
                .key("meta-rating-stars")
                .h(22.0)
                .gap(3.0)
                .center_y()
                .on_hover_change(|state: &mut DesktopState, over: bool, _tx: &mut Tx| {
                    if !over {
                        state.hovered_rating_star = None;
                    }
                })
                .children(star_els),
        )
        .child(el().grow(1.0))
        .child(content_rating_pill(item, theme))
}

fn content_rating_pill(item: &Item, theme: &PhoenixTheme) -> El {
    el().key("kv-content-rating")
        .h(18.0)
        .px(6.0)
        .radius(4.0)
        .center()
        .fill(theme.ctl)
        .child(
            text(content_rating_label(item.content_rating))
                .font(TYPE_MICRO_CONTROL)
                .color(theme.text_secondary),
        )
}

/// Persists a rating for `id` (SQLite-backed when a live library is open).
fn set_rating(state: &mut DesktopState, id: ItemId, rating: u8) {
    if state.reject_if_item_edit_blocked("change ratings") {
        return;
    }
    state.apply_item_rating(id, rating.min(MAX_RATING));
}

fn content_rating_label(rating: ContentRating) -> &'static str {
    match rating {
        ContentRating::Unrated => "Unrated",
        ContentRating::Safe => "Safe",
        ContentRating::Suggestive => "Suggestive",
        ContentRating::Explicit => "Explicit",
    }
}

// ── Flat property table ─────────────────────────────────────────────────────────────────────

/// One property row spec, rendered by [`property_row`] once the caller knows whether it is the
/// last row (the last row carries no trailing hairline).
struct PropertyRow {
    key: &'static str,
    label: &'static str,
    value: El,
    trailing: Option<El>,
    action: RowAction,
}

/// A row-level click action; rows without one stay passive.
#[derive(Clone, Copy)]
enum RowAction {
    None,
    ToggleFavourite(ItemId),
    ToggleSeen(ItemId),
}

/// Human label for a media kind, shown beside the file extension.
fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "Image",
        MediaKind::AnimatedImage => "Animated",
        MediaKind::Video => "Video",
        MediaKind::Other => "File",
    }
}

/// Only show properties known for the item. The first folder and its parent
/// describe where it is filed, independent of the subject of the media.
fn details_section(
    item: &Item,
    extra: Option<&InspectorExtraMeta>,
    state: &DesktopState,
    theme: &PhoenixTheme,
) -> El {
    let mut specs: Vec<PropertyRow> = Vec::new();
    let plain = |key: &'static str, label: &'static str, value: String| PropertyRow {
        key,
        label,
        value: value_text(&value, theme.text_primary),
        trailing: None,
        action: RowAction::None,
    };
    if item.width > 0 && item.height > 0 {
        specs.push(plain(
            "kv-dimensions",
            state.tr("inspector.dimensions"),
            format!("{} × {}", item.width, item.height),
        ));
    }
    specs.push(plain("kv-size", "File size", format_bytes(item.size_bytes)));
    if let Some(ms) = item.duration_ms {
        specs.push(plain("kv-duration", "Duration", format_duration(ms)));
    }
    if let Some(date) = extra.and_then(|extra| extra.date_label.as_deref()) {
        specs.push(plain("kv-added", "Added", date.to_string()));
    }
    specs.push(favourite_row(item, theme));
    specs.push(seen_row(item, theme));

    if let Some(extra) = extra {
        if let Some((name, count)) = &extra.parent_folder {
            specs.push(PropertyRow {
                key: "kv-parent-folder",
                label: "Parent folder",
                value: value_text(name, theme.text_primary),
                trailing: Some(count_text(
                    "kv-parent-folder-count".to_string(),
                    *count,
                    theme,
                )),
                action: RowAction::None,
            });
        }
        if let Some((name, count)) = &extra.character {
            specs.push(PropertyRow {
                key: "kv-character",
                label: "Character",
                value: value_text(name, theme.text_primary),
                trailing: Some(count_text("kv-character-count".to_string(), *count, theme)),
                action: RowAction::None,
            });
        }
        if let Some((name, count)) = &extra.series {
            specs.push(PropertyRow {
                key: "kv-series",
                label: "Series",
                value: value_text(name, theme.text_primary),
                trailing: Some(count_text("kv-series-count".to_string(), *count, theme)),
                action: RowAction::None,
            });
        }
        if let Some((name, count)) = &extra.folder_name {
            specs.push(PropertyRow {
                key: "kv-folder",
                label: "Folder",
                value: value_text(name, theme.text_primary),
                trailing: Some(count_text("kv-folder-count".to_string(), *count, theme)),
                action: RowAction::None,
            });
        }
    }

    let last = specs.len().saturating_sub(1);
    let mut table = col()
        .key("kv-table")
        .w_full()
        .padding(6.0)
        .radius(10.0)
        .continuous_corners()
        .fill(theme.card)
        .border(1.0, theme.border);
    for (index, spec) in specs.into_iter().enumerate() {
        table = table.child(property_row(spec, theme, index == last));
    }

    col()
        .key("details")
        .w_full()
        .gap(ui::GAP_INLINE)
        .child(section_head("details-head", "PROPERTIES", theme))
        .child(table)
        .child(folders_section(item, state, theme))
}

/// Full slash-separated folder hierarchy path (`Parent / Child / Leaf`) for an inspector pill,
/// cycle-safe against malformed parent links.
fn folder_full_path(state: &DesktopState, folder_id: FolderId) -> String {
    let mut parts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cur = Some(folder_id);
    while let Some(fid) = cur {
        if !seen.insert(fid) {
            break;
        }
        let Some(folder) = state.folder(fid) else {
            break;
        };
        parts.push(folder.name.as_str());
        cur = folder.parent_id;
    }
    if parts.is_empty() {
        return format!("Folder {}", folder_id.0);
    }
    parts.reverse();
    parts.join(" / ")
}

/// The folders an item lives in as clickable pills showing the full parent hierarchy; a click
/// jumps straight to that folder.
fn folders_section(item: &Item, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let label = row()
        .key("kv-folders-label")
        .w(64.0)
        .h(20.0)
        .center_y()
        .child(
            text(state.tr("inspector.folders"))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    let mut pills = row()
        .key("kv-folders-pills")
        .grow(1.0)
        .min_w(0.0)
        .flex_wrap()
        .items_center()
        .gap(5.0);
    let visible_folders: Vec<FolderId> = item
        .folders
        .iter()
        .copied()
        .filter(|&fid| !state.is_folder_locked(fid))
        .collect();
    if visible_folders.is_empty() {
        pills = pills.child(
            row().h(20.0).center_y().child(
                text(state.tr("filter.unfiled"))
                    .key("kv-folders-none")
                    .font(TYPE_META)
                    .color(theme.text_secondary),
            ),
        );
    }
    for folder_id in visible_folders {
        let full_path = folder_full_path(state, folder_id);
        pills = pills.child(
            row()
                .key(format!("folder-pill-{}", folder_id.0))
                .h(20.0)
                .max_w_full()
                .min_w(0.0)
                .px(7.0)
                .gap(4.0)
                .radius(10.0)
                .center_y()
                .role("button")
                .label(format!("Open folder {full_path}"))
                .help(full_path.clone())
                .focusable(true)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .on_press(move |state: &mut DesktopState| state.open_folder_generic(folder_id))
                .child(icon(&assets::FOLDER_SIMPLE, 11.0).color(theme.text_tertiary))
                .child(
                    text(full_path)
                        .min_w(0.0)
                        .shrink()
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary)
                        .truncate(),
                ),
        );
    }
    row()
        .key("kv-folders")
        .w_full()
        .items_start()
        .gap(5.0)
        .child(label)
        .child(pills)
}

/// One crisp property row (`h: 26.0`, `12.5 pt` labels and tabular values) inside the Properties
/// section.
fn property_row(spec: PropertyRow, theme: &PhoenixTheme, last: bool) -> El {
    let mut row_el = row()
        .key(spec.key)
        .w_full()
        .h(26.0)
        .px(6.0)
        .gap(ui::GAP_ROW)
        .radius(5.0)
        .items_center()
        .hover_fill(theme.hover);
    if !last {
        row_el = row_el.border_sides([0.0, 0.0, 1.0, 0.0], theme.border);
    }
    row_el = row_el
        .child(
            text(spec.label)
                .font(TYPE_PROP_LABEL)
                .color(theme.text_secondary)
                .w(88.0),
        )
        .child(
            row()
                .key(format!("{}-value", spec.key))
                .grow(1.0)
                .min_w(0.0)
                .gap(ui::GAP_INLINE)
                .items_center()
                .child(spec.value),
        );
    if let Some(trailing) = spec.trailing {
        row_el = row_el.child(trailing);
    }
    match spec.action {
        RowAction::None => row_el,
        RowAction::ToggleFavourite(id) => {
            row_el.on_background_press(move |state: &mut DesktopState| toggle_favourite(state, id))
        }
        RowAction::ToggleSeen(id) => {
            row_el.on_background_press(move |state: &mut DesktopState| toggle_seen(state, id))
        }
    }
}

/// Section heading (`14 pt` semibold sentence/uppercase title with generous breathing room).
/// Every Inspector section header (NOTES, SOURCE, TAGS, PROPERTIES, METADATA, SIMILAR,
/// ACTIONS): quiet 11 pt semibold tertiary caps.
fn section_head(key: &str, title: &str, theme: &PhoenixTheme) -> El {
    row().key(key).w_full().h(20.0).center_y().child(
        text(title)
            .font(TYPE_MICRO_SEMIBOLD)
            .color(theme.text_tertiary),
    )
}

fn value_text(value: &str, color: Color) -> El {
    text(value)
        .font(TYPE_PROP_VALUE)
        .color(color)
        .min_w(0.0)
        .truncate()
}

fn count_text(key: String, count: u32, theme: &PhoenixTheme) -> El {
    text(format_count(count))
        .key(key)
        .font(TYPE_MICRO_TABULAR)
        .color(theme.text_tertiary)
}

/// `Rating 3 / 5` as text: the readable mirror of the star row, so the value is legible when the
/// stars are too small to count and the row keeps its long-standing `kv-rating` key.
fn favourite_row(item: &Item, theme: &PhoenixTheme) -> PropertyRow {
    let heart: &'static rune::Icon = if item.favourite {
        &assets::HEART_FILLED
    } else {
        &assets::HEART_OUTLINE
    };
    let color = if item.favourite {
        theme.destructive
    } else {
        theme.text_secondary
    };
    PropertyRow {
        key: "kv-favourite",
        label: "Favorite",
        value: row()
            .key("kv-favourite-value-stack")
            .gap(5.0)
            .items_center()
            .child(icon(heart, 12.0).color(color))
            .child(value_text(if item.favourite { "Yes" } else { "No" }, color)),
        trailing: None,
        action: RowAction::ToggleFavourite(item.id),
    }
}

fn toggle_favourite(state: &mut DesktopState, id: ItemId) {
    if state.reject_if_item_edit_blocked("change favorites") {
        return;
    }
    let favourite = state
        .selected_item_detail
        .as_ref()
        .filter(|item| item.id == id)
        .is_some_and(|item| item.favourite);
    state.apply_item_favourite(id, !favourite);
}

fn seen_row(item: &Item, theme: &PhoenixTheme) -> PropertyRow {
    PropertyRow {
        key: "kv-seen",
        label: "Seen",
        value: row()
            .key("kv-seen-value-stack")
            .gap(5.0)
            .items_center()
            .child(value_text(
                if item.seen { "Yes" } else { "No" },
                if item.seen {
                    theme.text_primary
                } else {
                    theme.text_secondary
                },
            )),
        trailing: None,
        action: RowAction::ToggleSeen(item.id),
    }
}

fn toggle_seen(state: &mut DesktopState, id: ItemId) {
    if state.reject_if_item_edit_blocked("mark items seen") {
        return;
    }
    let seen = state
        .selected_item_detail
        .as_ref()
        .filter(|item| item.id == id)
        .is_some_and(|item| item.seen);
    state.apply_item_seen(id, !seen);
}

// ── Native multi-channel RGB histogram & Auto-Tagger panel ────────────────────────────────

fn format_compact_pixels(pixels: u64) -> String {
    if pixels >= 1_000_000 {
        format!("{:.2}M", pixels as f64 / 1_000_000.0)
    } else if pixels >= 1_000 {
        format!("{:.1}K", pixels as f64 / 1_000.0)
    } else {
        pixels.to_string()
    }
}

/// Eagle-beating 64-bin multi-channel RGB + Luminance GPU vector histogram with interactive
/// `[ C | R | G | B | L ]` channel switcher, crisp gridlines, layered polygons, and clean
/// non-truncated 2-column tonal telemetry stats.
fn histogram_section_bins(
    bins: Option<&assets::HistogramBins>,
    state: &DesktopState,
    theme: &PhoenixTheme,
) -> Option<El> {
    let bins = bins?.clone();
    let active_ch = state.histogram_channel;
    let is_dark = theme.dark;

    let mut switcher = row()
        .key("histogram-channels")
        .h(24.0)
        .padding(2.0)
        .gap(2.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .fill(theme.sidebar)
        .border(1.0, theme.border);
    for (label, ch, tint) in [
        ("C", HistogramChannel::Combined, theme.text_primary),
        ("R", HistogramChannel::Red, rgba(255, 114, 108, 1.0)),
        ("G", HistogramChannel::Green, rgba(74, 222, 128, 1.0)),
        ("B", HistogramChannel::Blue, rgba(96, 165, 250, 1.0)),
        ("L", HistogramChannel::Luma, theme.text_secondary),
    ] {
        let on = active_ch == ch;
        switcher = switcher.child(
            el().key(format!("histogram-ch-{label}"))
                .h(20.0)
                .px(7.0)
                .radius(4.5)
                .center()
                .role("button")
                .label(format!("Histogram channel {label}"))
                .focusable(true)
                .checked(on)
                .fill(if on {
                    theme.surface_elevated
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(theme.hover)
                .on_press(move |s: &mut DesktopState| {
                    s.histogram_channel = ch;
                })
                .child(text(label).font(TYPE_MICRO_SEMIBOLD).color(if on {
                    tint
                } else {
                    theme.text_tertiary
                })),
        );
    }

    let plot_bins = bins.clone();
    let plot_bg = if is_dark {
        rgba(8, 10, 15, 1.0)
    } else {
        rgba(237, 240, 247, 1.0)
    };
    let grid_line = if is_dark {
        rgba(255, 255, 255, 0.055)
    } else {
        rgba(15, 23, 42, 0.065)
    };

    let plot = el()
        .key("histogram-bars")
        .w_full()
        .h(HISTOGRAM_HEIGHT)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_SMALL)
        .fill(plot_bg)
        .border(1.0, theme.border)
        .shape_with(move |[w, h], _scale| {
            let mut shape = Shape::new();
            if w <= 2.0 || h <= 2.0 {
                return shape;
            }
            for i in 1..4 {
                let y = h * (i as f32) / 4.0;
                shape = shape.line([0.0, y], [w, y], 1.0, LineCap::Butt, grid_line);
            }
            for i in 1..8 {
                let x = w * (i as f32) / 8.0;
                shape = shape.line([x, 0.0], [x, h], 1.0, LineCap::Butt, grid_line);
            }
            let push_channel = |s: Shape, arr: &[f32; 64], fill: Color, stroke: Color| -> Shape {
                let mut top_pts = Vec::with_capacity(64);
                for (i, &val) in arr.iter().enumerate() {
                    let x = (i as f32 / 63.0) * w;
                    let y = (h - val.clamp(0.0, 1.0) * (h - 6.0) - 1.0).clamp(1.0, h);
                    top_pts.push([x, y]);
                }
                let mut poly = top_pts.clone();
                poly.push([w, h]);
                poly.push([0.0, h]);
                s.fill(poly, fill).stroke(top_pts, 1.25, stroke)
            };
            match active_ch {
                HistogramChannel::Combined => {
                    shape = push_channel(
                        shape,
                        &plot_bins.luma,
                        rgba(210, 218, 235, if is_dark { 0.14 } else { 0.18 }),
                        rgba(210, 218, 235, if is_dark { 0.45 } else { 0.50 }),
                    );
                    shape = push_channel(
                        shape,
                        &plot_bins.b,
                        rgba(56, 139, 253, 0.30),
                        rgba(96, 165, 250, 0.90),
                    );
                    shape = push_channel(
                        shape,
                        &plot_bins.g,
                        rgba(46, 196, 106, 0.28),
                        rgba(74, 222, 128, 0.90),
                    );
                    shape = push_channel(
                        shape,
                        &plot_bins.r,
                        rgba(248, 81, 73, 0.28),
                        rgba(255, 114, 108, 0.90),
                    );
                }
                HistogramChannel::Red => {
                    shape = push_channel(
                        shape,
                        &plot_bins.r,
                        rgba(248, 81, 73, 0.36),
                        rgba(255, 114, 108, 0.96),
                    );
                }
                HistogramChannel::Green => {
                    shape = push_channel(
                        shape,
                        &plot_bins.g,
                        rgba(46, 196, 106, 0.36),
                        rgba(74, 222, 128, 0.96),
                    );
                }
                HistogramChannel::Blue => {
                    shape = push_channel(
                        shape,
                        &plot_bins.b,
                        rgba(56, 139, 253, 0.36),
                        rgba(96, 165, 250, 0.96),
                    );
                }
                HistogramChannel::Luma => {
                    shape = push_channel(
                        shape,
                        &plot_bins.luma,
                        rgba(210, 218, 235, 0.30),
                        rgba(226, 232, 245, 0.92),
                    );
                }
            }
            shape
        });

    let stat_row = |label: &'static str, value: String| {
        row()
            .w_full()
            .h(18.0)
            .justify_between()
            .center_y()
            .child(text(label).font(TYPE_META).color(theme.text_tertiary))
            .child(
                text(value)
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_primary),
            )
    };

    let stats_grid = row()
        .key("histogram-stats")
        .w_full()
        .equal_columns(2)
        .gap(14.0)
        .child(
            col()
                .gap(2.0)
                .child(stat_row("Mean", format!("{:.1}", bins.mean)))
                .child(stat_row("Mode", bins.mode.to_string()))
                .child(stat_row("Pixels", format_compact_pixels(bins.pixel_count)))
                .child(stat_row("Peak", format!("{:.1}%", bins.peak_pct))),
        )
        .child(
            col()
                .gap(2.0)
                .child(stat_row("Median", bins.median.to_string()))
                .child(stat_row("Std Dev", format!("{:.1}", bins.std_dev)))
                .child(stat_row(
                    "Range",
                    format!("{}–{}", bins.min_val, bins.max_val),
                ))
                .child(stat_row("Clipped", format!("{:.2}%", bins.clipped_pct))),
        );

    Some(
        col()
            .key("histogram")
            .w_full()
            .padding(ui::PAD_PANEL)
            .gap(10.0)
            .radius(10.0)
            .continuous_corners()
            .fill(theme.card)
            .border(1.0, theme.border)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .gap(ui::GAP_INLINE)
                    .child(section_head("histogram-head", "Histogram", theme))
                    .child(el().grow(1.0))
                    .child(switcher),
            )
            .child(plot)
            .child(stats_grid),
    )
}

/// WD3 works on pixels. Prompt metadata has a separate, explicit review action.
fn auto_tagger_card(item: &Item, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let item_id = item.id;
    let ready = state.wd3_ready();
    let label = if ready {
        "Review image tags…"
    } else {
        "Set up WD3…"
    };
    let thresh = state.prefs.auto_tag_general_threshold;

    col()
        .key("inspector-autotagger")
        .w_full()
        .padding(ui::PAD_PANEL)
        .gap(9.0)
        .radius(10.0)
        .continuous_corners()
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(ui::GAP_INLINE)
                .child(icon(&assets::SPARKLE, 15.0).color(rgba(167, 139, 250, 1.0)))
                .child(
                    text("Auto-Tagger")
                        .font(TYPE_BODY_SEMIBOLD)
                        .color(theme.text_primary),
                )
                .child(el().grow(1.0))
                .child(
                    el().key("inspector-autotag-settings")
                        .h(22.0)
                        .px(7.0)
                        .radius(5.0)
                        .center()
                        .role("button")
                        .label("Configure Auto-Tagging")
                        .help("Open Auto-Tagging settings")
                        .focusable(true)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                            crate::viewer::leave_for_panel(s, tx);
                            s.open_settings(SettingsTab::AutoTagging);
                        })
                        .child(
                            text("Configure")
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.text_secondary),
                        ),
                ),
        )
        .child(
            row()
                .key("inspector-autotag-run")
                .w_full()
                .h(32.0)
                .px(10.0)
                .gap(7.0)
                .center()
                .radius(7.0)
                .continuous_corners()
                .role("button")
                .label(label)
                .focusable(true)
                .press_scale(0.96)
                .fill(rgba(139, 92, 246, if theme.dark { 0.20 } else { 0.12 }))
                .hover_fill(rgba(139, 92, 246, if theme.dark { 0.30 } else { 0.18 }))
                .border(1.0, rgba(167, 139, 250, 0.45))
                .on_press(move |s: &mut DesktopState, tx: &mut Tx| {
                    crate::viewer::leave_for_panel(s, tx);
                    if !s.wd3_ready() {
                        s.open_settings(SettingsTab::AutoTagging);
                    } else {
                        s.trigger_auto_tag(&[item_id]);
                    }
                })
                .child(icon(&assets::SPARKLE, ui::ICON_INLINE).color(rgba(167, 139, 250, 1.0)))
                .child(
                    text(label)
                        .font(TYPE_META_MEDIUM)
                        .color(if theme.dark {
                            rgba(221, 214, 254, 1.0)
                        } else {
                            rgba(91, 33, 182, 1.0)
                        })
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                )
                .child(el().grow(1.0))
                .child(
                    text(if ready {
                        format!("≥{:.0}%", thresh * 100.0)
                    } else {
                        String::new()
                    })
                    .font(TYPE_MICRO_TABULAR)
                    .color(theme.text_tertiary),
                ),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(ui::GAP_INLINE)
                .child(
                    text(if ready {
                        "WD3 · Local CPU"
                    } else {
                        "Local image tagging"
                    })
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
                )
                .child(
                    row()
                        .key("inspector-export-btn")
                        .h(24.0)
                        .px(9.0)
                        .gap(5.0)
                        .center_y()
                        .radius(ui::RADIUS_SMALL)
                        .role("button")
                        .label("Export item")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .border(1.0, theme.border)
                        .on_press(|s: &mut DesktopState| s.open_dialog(Dialog::Export))
                        .child(icon(&assets::EXPORT, 12.0).color(theme.text_secondary))
                        .child(
                            text("Export")
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.text_primary),
                        ),
                ),
        )
}

/// Compact Camera / EXIF card displaying standard photographic metadata (Camera, Lens, Focal
/// length, Aperture, Shutter speed, ISO, DateTimeOriginal) and GPS Location when present on the
/// file.
fn camera_exif_section(
    exif: &phoenix_media::exif_meta::CameraExif,
    theme: &PhoenixTheme,
) -> Option<El> {
    let rows = exif.display_rows();
    let gps = exif.gps_coords().and_then(|_| {
        Some((
            exif.gps_label()?,
            exif.gps_copy_text()?,
            exif.gps_maps_url()?,
        ))
    });
    if rows.is_empty() && gps.is_none() {
        return None;
    }
    let has_gps = gps.is_some();
    let last = rows.len().saturating_sub(1);
    let mut table = col()
        .key("camera-exif-table")
        .w_full()
        .padding(6.0)
        .radius(10.0)
        .continuous_corners()
        .fill(theme.card)
        .border(1.0, theme.border);
    for (index, (label, value)) in rows.into_iter().enumerate() {
        let mut row_el = row()
            .key(format!("camera-exif-{index}"))
            .w_full()
            .min_h(22.0)
            .py(2.0)
            .px(4.0)
            .gap(ui::GAP_INLINE)
            .items_center()
            .hover_fill(theme.hover);
        if index != last || has_gps {
            row_el = row_el.border_sides([0.0, 0.0, 1.0, 0.0], theme.border);
        }
        table = table.child(
            row_el
                .child(
                    text(label)
                        .font(TYPE_PROP_LABEL)
                        .color(theme.text_tertiary)
                        .w(68.0),
                )
                .child(
                    row()
                        .key(format!("camera-exif-{index}-value"))
                        .grow(1.0)
                        .min_w(0.0)
                        .child(value_text(&value, theme.text_primary)),
                ),
        );
    }
    if let Some((gps_label, copy_text, maps_url)) = gps {
        let copy_value = copy_text.clone();
        let open_url = maps_url.clone();
        table = table.child(
            row()
                .key("camera-exif-location")
                .w_full()
                .min_h(24.0)
                .py(2.0)
                .px(4.0)
                .gap(ui::GAP_INLINE)
                .items_center()
                .hover_fill(theme.hover)
                .child(
                    text("Location")
                        .font(TYPE_PROP_LABEL)
                        .color(theme.text_tertiary)
                        .w(68.0),
                )
                .child(
                    row()
                        .key("camera-exif-location-value")
                        .grow(1.0)
                        .min_w(0.0)
                        .child(value_text(&gps_label, theme.text_primary)),
                )
                .child(
                    el().key("camera-exif-location-copy")
                        .size(22.0, 22.0)
                        .radius(4.0)
                        .center()
                        .role("button")
                        .label("Copy coordinates")
                        .focusable(true)
                        .hover_fill(theme.ctl_strong)
                        .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
                            tx.copy(copy_value.clone());
                            state.status_toast = Some("Copied coordinates".to_string());
                        })
                        .child(icon(&assets::COPY, 13.0).color(theme.text_secondary)),
                )
                .child(
                    el().key("camera-exif-location-open-maps")
                        .size(22.0, 22.0)
                        .radius(4.0)
                        .center()
                        .role("button")
                        .label("Open in OpenStreetMap")
                        .help("Open in OpenStreetMap")
                        .focusable(true)
                        .hover_fill(theme.ctl_strong)
                        .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
                            match tx.open_url(&open_url) {
                                Ok(()) => {
                                    state.status_toast =
                                        Some("Opening location in OpenStreetMap".to_string());
                                }
                                Err(_) => {
                                    state.status_toast = Some(
                                        "Could not open location in OpenStreetMap".to_string(),
                                    );
                                }
                            }
                        })
                        .child(icon(&assets::EXTERNAL_LINK, 13.0).color(theme.text_secondary)),
                ),
        );
    }
    Some(
        col()
            .key("camera-exif-section")
            .w_full()
            .gap(ui::GAP_INLINE)
            .child(section_head("camera-exif-head", "CAMERA / EXIF", theme))
            .child(table),
    )
}

/// Compact key/value rows for the file's embedded metadata (PNG text chunks, the Stable
/// Diffusion `parameters` prompt, the container/format header), the native equivalent of Eagle's
/// metadata plugins.
fn metadata_section_entries(entries: &[(String, String)], theme: &PhoenixTheme) -> Option<El> {
    if entries.is_empty() {
        return None;
    }

    let mut table = col().key("metadata").w_full();
    let shown = entries.len().min(MAX_METADATA_ROWS);
    for (index, (key, value)) in entries.iter().take(shown).enumerate() {
        let last = index + 1 == shown;
        // A short, truncated graph is unreadable. The review reads the complete
        // metadata from the original on demand.
        let value = if (key.eq_ignore_ascii_case("prompt") || key.eq_ignore_ascii_case("workflow"))
            && value.trim_start().starts_with('{')
        {
            "ComfyUI workflow"
        } else {
            value.as_str()
        };
        let mut row_el = row()
            .key(format!("metadata-{index}"))
            .w_full()
            .min_h(20.0)
            .py(2.0)
            .px(4.0)
            .gap(ui::GAP_INLINE)
            .items_center()
            .hover_fill(theme.hover);
        if !last {
            row_el = row_el.border_sides([0.0, 0.0, 1.0, 0.0], theme.border);
        }
        table = table.child(
            row_el
                .child(
                    text(key)
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .w(72.0),
                )
                .child(
                    row()
                        .key(format!("metadata-{index}-value"))
                        .grow(1.0)
                        .min_w(0.0)
                        .child(value_text(value, theme.text_secondary)),
                ),
        );
    }

    Some(
        col()
            .key("metadata-section")
            .w_full()
            .gap(ui::GAP_INLINE)
            .child(section_head("metadata-head", "METADATA", theme))
            .child(table),
    )
}

// ── Notes & source URL ─────────────────────────────────────────────────────────────────────

/// The two free-text fields Eagle keeps on every item: the annotation note and the source URL.
/// Both save through the persistence methods (`apply_item_annotation` / `apply_item_url`).
fn editor_section(item: &Item, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let item_id = item.id;
    let url = item.url.clone().unwrap_or_default();
    let has_url = !url.trim().is_empty();

    let mut source = row()
        .key("source-row")
        .w_full()
        .h(26.0)
        .gap(4.0)
        .center_y()
        .child(
            text_input(&state.inspector_url_edit, TYPE_CONTROL)
                .key("inspector-url-input")
                .single_line()
                .max_len(400)
                .h(26.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.ctl)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("Source URL")
                .placeholder("Add source URL…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(theme.accent.alpha(0.25))
                .on_edit(|state: &mut DesktopState| &mut state.inspector_url_edit)
                .on_input_change(|state: &mut DesktopState, _tx| {
                    state
                        .inspector_url_input
                        .clone_from(&state.inspector_url_edit.text);
                })
                .on_submit(move |state: &mut DesktopState, _tx| {
                    let value = state.inspector_url_input.clone();
                    if state.reject_if_item_edit_blocked("edit the source URL") {
                        return;
                    }
                    state.apply_item_url(item_id, value);
                })
                .on_focus_change(move |state: &mut DesktopState, focused: bool, _tx| {
                    if !focused {
                        let value = state.inspector_url_input.clone();
                        let current = state
                            .selected_item_detail
                            .as_ref()
                            .filter(|item| item.id == item_id)
                            .and_then(|item| item.url.clone())
                            .unwrap_or_default();
                        if value.trim() != current.trim()
                            && !state.reject_if_item_edit_blocked("edit the source URL")
                        {
                            state.apply_item_url(item_id, value);
                        }
                    }
                }),
        );
    if has_url {
        let target = url.clone();
        source = source.child(
            el().key("inspector-url-open")
                .size(24.0, 24.0)
                .radius(4.0)
                .center()
                .role("button")
                .label("Open source URL in the browser")
                .focusable(true)
                .hover_fill(theme.hover)
                .on_press(
                    move |state: &mut DesktopState, tx: &mut Tx| match tx.open_url(&target) {
                        Ok(()) => state.status_toast = Some(format!("Opening {target}")),
                        Err(_) => {
                            state.status_toast =
                                Some("That source URL cannot be opened".to_string());
                        }
                    },
                )
                .child(icon(&assets::EXTERNAL_LINK, 15.0).color(theme.text_secondary)),
        );
    }

    col()
        .key("editor-section")
        .w_full()
        .gap(ui::GAP_ROW)
        .child(
            col()
                .key("notes")
                .w_full()
                .gap(4.0)
                .child(section_head("notes-head", "NOTES", theme))
                .child(
                    text_input(&state.inspector_note_edit, TYPE_CONTROL)
                        .key("inspector-note-input")
                        .single_line()
                        .max_len(600)
                        .h(26.0)
                        .w_full()
                        .min_w(0.0)
                        .align_y(Align::Center)
                        .fill(theme.ctl)
                        .radius(4.0)
                        .px(6.0)
                        .focusable(true)
                        .label("Note")
                        .placeholder("Add a note…", theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .selection_color(theme.accent.alpha(0.25))
                        .on_edit(|state: &mut DesktopState| &mut state.inspector_note_edit)
                        .on_input_change(|state: &mut DesktopState, _tx| {
                            state
                                .inspector_note_input
                                .clone_from(&state.inspector_note_edit.text);
                        })
                        .on_submit(move |state: &mut DesktopState, _tx| {
                            let note = state.inspector_note_input.clone();
                            if state.reject_if_item_edit_blocked("edit notes") {
                                return;
                            }
                            state.apply_item_annotation(item_id, note);
                        })
                        .on_focus_change(move |state: &mut DesktopState, focused: bool, _tx| {
                            if !focused {
                                let note = state.inspector_note_input.clone();
                                let current = state
                                    .selected_item_detail
                                    .as_ref()
                                    .filter(|item| item.id == item_id)
                                    .and_then(|item| item.annotation.clone())
                                    .unwrap_or_default();
                                if note.trim() != current.trim()
                                    && !state.reject_if_item_edit_blocked("edit notes")
                                {
                                    state.apply_item_annotation(item_id, note);
                                }
                            }
                        }),
                ),
        )
        .children(crate::ai_vision::inspector_section(item, state, theme))
        .child(
            col()
                .key("source")
                .w_full()
                .gap(4.0)
                .child(section_head("source-head", "SOURCE", theme))
                .child(source),
        )
}

// ── Similar strip ───────────────────────────────────────────────────────────────────────────

fn similar_section(
    item_id: ItemId,
    extra: &InspectorExtraMeta,
    waker: Option<rune::Waker>,
    theme: &PhoenixTheme,
) -> El {
    let mut tiles = row().key("similar").w_full().equal_columns(5).gap(5.0);
    let has_ids = !extra.similar_items.is_empty();
    for (index, path) in extra.similar_paths.iter().take(5).enumerate() {
        let target_id = extra.similar_items.get(index).map(|(id, _)| *id);
        let mut tile = el()
            .key(format!("similar-{index}"))
            .w_full()
            .h(48.0)
            .radius(5.0)
            .continuous_corners()
            .clip_rounded(5.0)
            .fill(theme.cell)
            .border(1.0, theme.img_outline);
        if let Some(pixels) = assets::load_tile_async(path, waker.clone()) {
            tile = tile.pixels_fit(&pixels, SurfaceFit::Fill);
        }
        if has_ids && let Some(sim_id) = target_id {
            tile = tile
                .role("button")
                .label("Open similar item")
                .help("Jump to similar item")
                .press_scale(0.96)
                .hover_border(theme.accent)
                .on_press(move |s: &mut DesktopState| {
                    if !s.reject_if_item_locked(sim_id, "open this item") {
                        s.select_single(sim_id);
                    }
                });
        }
        tiles = tiles.child(tile);
    }

    let mut head = row()
        .key("similar-head")
        .w_full()
        .h(20.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .child(
            text("SIMILAR")
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_tertiary),
        )
        .child(el().grow(1.0));
    if extra.similar_more_count > 0 {
        let label = format!("+{} more", extra.similar_more_count);
        head = head.child(
            row()
                .key("similar-more")
                .h(18.0)
                .px(6.0)
                .radius(4.0)
                .center_y()
                .role("button")
                .label(format!("Show all similar items ({label})"))
                .help("Show all similar items in the library")
                .focusable(true)
                .press_scale(0.96)
                .hover_fill(theme.hover)
                .on_press(move |s: &mut DesktopState, tx: &mut Tx| {
                    if !s.reject_if_item_locked(item_id, "find similar items") {
                        crate::viewer::leave_for_panel(s, tx);
                        s.start_image_search(crate::image_search::ImageSource::Item(item_id));
                    }
                })
                .child(text(label).font(TYPE_MICRO).color(theme.text_secondary)),
        );
    }

    col()
        .key("similar-section")
        .w_full()
        .gap(ui::GAP_INLINE)
        .child(head)
        .child(tiles)
}

// ── Tags ────────────────────────────────────────────────────────────────────────────────────

/// A tag in display order within its group, with its index among all confirmed or suggested
/// tags (so element keys stay stable across grouping).
struct GroupedTag<'a> {
    tag: &'a TagAssignment,
    index: usize,
}

fn tags_section(
    item: &Item,
    extra: Option<&InspectorExtraMeta>,
    state: &DesktopState,
    theme: &PhoenixTheme,
    catalog: TagCatalogRef<'_>,
    inner_w: f32,
) -> El {
    let mut confirmed_index = 0usize;
    let mut suggested_index = 0usize;
    let mut groups: Vec<(String, Vec<GroupedTag<'_>>)> = Vec::new();

    for tag in &item.tags {
        let group_name = state
            .tag_catalog
            .get(&tag.tag_id)
            .map(|info| info.group.clone())
            .unwrap_or_else(|| "Tags".to_string());
        let index = if tag.suggested {
            let index = suggested_index;
            suggested_index += 1;
            index
        } else {
            let index = confirmed_index;
            confirmed_index += 1;
            index
        };
        match groups.iter_mut().find(|(name, _)| *name == group_name) {
            Some((_, tags)) => tags.push(GroupedTag { tag, index }),
            None => groups.push((group_name, vec![GroupedTag { tag, index }])),
        }
    }
    groups.sort_by(|(a, _), (b, _)| {
        group_rank(a)
            .cmp(&group_rank(b))
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });

    let suggested_count = suggested_index;
    let total_tags = extra
        .map(|extra| extra.total_tag_count)
        .filter(|count| *count > 0)
        .unwrap_or(item.tags.len() as u32);

    let mut head = row()
        .key("tags-head")
        .w_full()
        .h(20.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .child(
            text(state.tr("inspector.tags").to_uppercase())
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_tertiary),
        )
        .child(
            text(total_tags.to_string())
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_tertiary),
        )
        .child(el().grow(1.0));
    if suggested_count > 0 {
        head = head.child(accept_all_button(suggested_count, theme));
    }

    let hovered_valid = state.hovered_suggested_tag.filter(|id| {
        item.tags
            .iter()
            .any(|tag| tag.suggested && tag.tag_id == *id)
    });

    let mut section = col().key("tags").w_full().gap(ui::GAP_ROW).child(head);
    for (group_index, (group_name, tags)) in groups.iter().enumerate() {
        let dot = group_color(group_name, theme);
        let mut chips = row()
            .key(format!("tag-chips-{group_index}"))
            .w_full()
            .min_w(0.0)
            .flex_wrap()
            .gap(5.0);
        for grouped in tags {
            let chip = if grouped.tag.suggested {
                let active = hovered_valid == Some(grouped.tag.tag_id)
                    || (hovered_valid.is_none() && grouped.index == 0);
                suggested_chip(grouped.index, grouped.tag, active, dot, theme, catalog)
            } else {
                confirmed_chip(grouped.index, grouped.tag, item.id, theme, catalog)
            };
            chips = chips.child(chip.max_w(inner_w));
        }
        // Keep every category visually uniform: category header on its own row,
        // full-width wrapped tag chips directly underneath.
        let head = row()
            .key(format!("tag-group-head-{group_index}"))
            .w_full()
            .h(16.0)
            .gap(5.0)
            .center_y()
            .child(el().size(6.0, 6.0).radius(3.0).fill(dot))
            .child(
                text(group_name.clone())
                    .help(group_name.clone())
                    .min_w(0.0)
                    .shrink()
                    .truncate()
                    .font(TYPE_MICRO)
                    .color(theme.text_secondary),
            );
        section = section.child(
            col()
                .key(format!("tag-group-{group_index}"))
                .w_full()
                .gap(ui::GAP_INLINE)
                .child(head)
                .child(chips),
        );
    }
    section = section.child(add_tag_row(item.id, state, theme));
    if let Some(label) = extra.and_then(|extra| extra.other_tags_label.as_deref()) {
        section = section.child(
            row()
                .key("tags-other")
                .w_full()
                .h(20.0)
                .gap(5.0)
                .center_y()
                .child(text(label).font(TYPE_MICRO).color(theme.text_secondary)),
        );
    }
    if let Some(line) = provenance_line(extra, item) {
        section = section.child(
            text(line)
                .key("tag-provenance-0")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    }
    section
}

/// `(ink, fill, border, hover_fill)` for the quiet desktop `Accept N` chip, tuned so the
/// composited 11 px label clears WCAG AA (>= 4.5:1) over `theme.sidebar` in both themes.
fn accept_all_colors(theme: &PhoenixTheme) -> (Color, Color, Color, Color) {
    (
        theme.text_primary,
        theme.accent.alpha(0.09),
        theme.accent.alpha(0.36),
        theme.accent.alpha(0.15),
    )
}

/// Quiet desktop secondary button: a 20 pt outlined accent chip, never a filled iOS pill.
fn accept_all_button(suggested_count: usize, theme: &PhoenixTheme) -> El {
    let (ink, fill, border, hover) = accept_all_colors(theme);
    el().key("tag-accept-all")
        .h(20.0)
        .px(7.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(format!("Accept {suggested_count} suggested tags"))
        .focusable(true)
        .fill(fill)
        .border(1.0, border)
        .hover_fill(hover)
        .on_press(accept_all_suggested)
        .child(
            text(format!("Accept {suggested_count}"))
                .font(TYPE_MICRO_CONTROL)
                .color(ink),
        )
}

fn group_rank(group: &str) -> u8 {
    match group {
        "Clothing" => 0,
        "Hair & eyes" => 1,
        _ => 2,
    }
}

fn group_color(group: &str, theme: &PhoenixTheme) -> Color {
    match group {
        "Clothing" => theme.tag_clothing,
        "Hair & eyes" => theme.tag_hair,
        _ => theme.text_tertiary,
    }
}

/// Zero-copy borrowed reference to either `state.tag_catalog` or a test `TagCatalog`.
#[derive(Clone, Copy)]
enum TagCatalogRef<'a> {
    State(&'a HashMap<TagId, crate::state::TagDisplayInfo>),
    #[cfg(test)]
    Owned(&'a TagCatalog),
}

impl<'a> TagCatalogRef<'a> {
    fn name(self, id: TagId) -> Option<&'a str> {
        match self {
            Self::State(map) => map.get(&id).map(|info| info.name.as_str()),
            #[cfg(test)]
            Self::Owned(cat) => cat.name(id),
        }
    }
}

/// Readable tag catalog for the inspector: resolves `TagId`s to names.
#[cfg(test)]
#[derive(Debug, Default, Clone)]
struct TagCatalog {
    names: HashMap<TagId, String>,
}

#[cfg(test)]
impl TagCatalog {
    fn name(&self, id: TagId) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }
}

/// Chip label: the catalog name when resolvable, otherwise the numeric id (unresolved).
#[cfg(test)]
fn tag_label(tag: &TagAssignment, catalog: &TagCatalog) -> String {
    tag_label_ref(tag, TagCatalogRef::Owned(catalog))
}

fn tag_label_ref(tag: &TagAssignment, catalog: TagCatalogRef<'_>) -> String {
    catalog
        .name(tag.tag_id)
        .map(str::to_string)
        .unwrap_or_else(|| format!("#{}", tag.tag_id.0))
}

/// Eagle-style color-coded confirmed tag pill (`h: 27`, `12.5 pt` text, 10-hue semantic palette):
/// clicking filters by the tag (`Alt+Click` adds a negative `−tag` exclusion), and the trailing
/// `×` pill removes the tag from the item.
fn confirmed_chip(
    index: usize,
    tag: &TagAssignment,
    item_id: ItemId,
    theme: &PhoenixTheme,
    catalog: TagCatalogRef<'_>,
) -> El {
    let tag_id = tag.tag_id;
    let label = tag_label_ref(tag, catalog);
    let group = match catalog {
        TagCatalogRef::State(map) => map
            .get(&tag_id)
            .map(|info| info.group.as_str())
            .unwrap_or(""),
        #[cfg(test)]
        TagCatalogRef::Owned(_) => "",
    };
    let pal = theme.info_tag(&label, group);
    let chip_label = label.clone();
    let remove_label = format!("Remove tag {label}");
    el().key(format!("tag-{index}"))
        .h(27.0)
        .pl(10.0)
        .pr(5.0)
        .gap(5.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label(format!("Filter by {label}"))
        .help(format!(
            "Click to filter by #{label} · Alt+Click to exclude"
        ))
        .press_scale(0.96)
        .focusable(true)
        .fill(pal.fill)
        .border(1.0, pal.border)
        .hover_brightness(1.12)
        .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
            if tx.mods().alt {
                let pred = TagPredicate::Not(tag_id);
                if !state.filter.tags.contains(&pred) {
                    state.filter.tags.push(pred);
                    state.refresh_live_query();
                }
            } else {
                filter_by_tag(state, tag_id);
            }
        })
        .child(
            text(chip_label)
                .min_w(0.0)
                .shrink()
                .truncate()
                .font(TYPE_TAG)
                .color(pal.ink),
        )
        .child(
            el().key(format!("tag-remove-{index}"))
                .size(18.0, 18.0)
                .radius(4.0)
                .center()
                .role("button")
                .label(remove_label)
                .focusable(true)
                .hover_fill(pal.border.alpha(0.35))
                .on_press(move |state: &mut DesktopState| {
                    if !state.reject_if_item_edit_blocked("remove tags") {
                        state.apply_item_remove_tag(item_id, tag_id);
                    }
                })
                .child(icon(&assets::X_MARK, 10.0).color(pal.ink.alpha(0.75))),
        )
}

/// Toggles one `Has(tag)` filter: clicking a tag adds it to the active tag filters (AND), and
/// clicking an already filtered tag removes just that one. The open folder, view and history
/// stay as they are, so the sidebar never desyncs from the grid.
fn filter_by_tag(state: &mut DesktopState, tag_id: TagId) {
    let name = state
        .tag_catalog
        .get(&tag_id)
        .map(|info| info.name.clone())
        .unwrap_or_else(|| format!("#{}", tag_id.0));
    if !state.toggle_tag_filter(tag_id) {
        state.clear_matching_toast_filter(crate::state::ToastFilterLink::Tag(tag_id));
        state.status_toast = Some(format!("Cleared tag filter “{name}”"));
        return;
    }
    state.status_toast_filter = Some(crate::state::ToastFilterLink::Tag(tag_id));
    state.status_toast = Some(format!("Filtering by tag “{name}” · Click × to clear"));
}

/// Inline `+ Add tag` field: Enter adds a confirmed user tag and clears the field.
fn add_tag_row(item_id: ItemId, state: &DesktopState, theme: &PhoenixTheme) -> El {
    row()
        .key("inspector-add-tag")
        .w_full()
        .h(26.0)
        .px(8.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(icon(&assets::PLUS, 12.0).color(theme.text_tertiary))
        .child(
            text_input(&state.inspector_tag_edit, TYPE_CONTROL)
                .key("inspector-tag-input")
                .single_line()
                .max_len(48)
                .h(20.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .label("Add tag")
                .placeholder("Add tag…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(theme.accent.alpha(0.25))
                .on_edit(|state: &mut DesktopState| &mut state.inspector_tag_edit)
                .on_focus_change(move |state: &mut DesktopState, focused: bool, _tx| {
                    state.tag_field_focus(TagFieldTarget::Item(item_id), focused);
                })
                .on_input_change(|state: &mut DesktopState, _tx| {
                    state
                        .inspector_tag_input
                        .clone_from(&state.inspector_tag_edit.text);
                    state.tag_field_typed();
                })
                .on_input_key(|state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx| {
                    state.tag_field_key(ev)
                })
                .on_submit(move |state: &mut DesktopState, _tx| {
                    let text = state.inspector_tag_input.clone();
                    if state.reject_if_item_edit_blocked("add tags") {
                        return;
                    }
                    state.apply_item_add_tag(item_id, &text);
                    state.inspector_tag_edit = TextEdit::default();
                    state.inspector_tag_input.clear();
                    state.refresh_tag_popup_cache();
                }),
        )
}

/// Muted AI-suggested chip: the active/hovered suggestion carries inline 16 pt Accept and
/// Reject buttons while quieter suggestions render as outlined chips in their group's accent
/// colour, revealing Accept/Reject on hover.
fn suggested_chip(
    index: usize,
    tag: &TagAssignment,
    active: bool,
    group_color: Color,
    theme: &PhoenixTheme,
    catalog: TagCatalogRef<'_>,
) -> El {
    let tag_id = tag.tag_id;
    let label = tag_label_ref(tag, catalog);
    let hover_handler = move |state: &mut DesktopState, inside: bool, _tx: &mut Tx| {
        if inside {
            state.hovered_suggested_tag = Some(tag_id);
        } else if state.hovered_suggested_tag == Some(tag_id) {
            state.hovered_suggested_tag = None;
        }
    };
    let pal = theme.info_tag(&label, "");
    let border_col = if group_color != theme.border {
        group_color.alpha(0.55)
    } else {
        pal.border
    };
    if !active {
        return row()
            .key(format!("suggested-tag-{index}"))
            .h(26.0)
            .px(8.0)
            .gap(5.0)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .center()
            .fill(pal.fill)
            .hover_fill(pal.fill)
            .border(1.0, border_col)
            .border_dash(4.0, 3.0)
            .role("button")
            .label(format!("Accept {label}"))
            .focusable(true)
            .on_hover_change(hover_handler)
            .on_press(move |state: &mut DesktopState| accept_tag(state, tag_id))
            .child(
                text(format!("✦ {label}"))
                    .help(label.clone())
                    .min_w(0.0)
                    .shrink()
                    .truncate()
                    .font(TYPE_TAG)
                    .color(pal.ink),
            );
    }
    row()
        .key(format!("suggested-tag-{index}"))
        .h(26.0)
        .pl(8.0)
        .pr(4.0)
        .gap(5.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .items_center()
        .fill(pal.fill)
        .border(1.0, border_col)
        .on_hover_change(hover_handler)
        .child(
            text(format!("✦ {label}"))
                .help(label.clone())
                .min_w(0.0)
                .shrink()
                .truncate()
                .font(TYPE_TAG)
                .color(pal.ink),
        )
        .child(
            el().key(format!("tag-accept-{index}"))
                .size(18.0, 18.0)
                .radius(4.0)
                .center()
                .role("button")
                .label(format!("Accept {label}"))
                .focusable(true)
                .fill(theme.accent_fill)
                .on_press(move |state: &mut DesktopState| accept_tag(state, tag_id))
                .child(icon(&assets::CHECK, 10.0).color(theme.on_accent)),
        )
        .child(
            el().key(format!("tag-reject-{index}"))
                .size(18.0, 18.0)
                .radius(4.0)
                .center()
                .role("button")
                .label(format!("Reject {label}"))
                .focusable(true)
                .hover_fill(pal.border.alpha(0.35))
                .on_press(move |state: &mut DesktopState| reject_tag(state, tag_id))
                .child(icon(&assets::X_MARK, 10.0).color(pal.ink)),
        )
}

fn accept_tag(state: &mut DesktopState, tag_id: TagId) {
    if state.hovered_suggested_tag == Some(tag_id) {
        state.hovered_suggested_tag = None;
    }
    let Some(item_id) = state.selected_item_detail.as_ref().map(|item| item.id) else {
        return;
    };
    confirm_suggested_tag(state, item_id, tag_id);
}

/// Confirms one AI-suggested tag: the chip turns into a normal tag in memory and the assignment
/// is written through to the live library (an upsert keeps the same tag id and clears
/// `suggested`, exactly like a tag the user typed).
fn confirm_suggested_tag(state: &mut DesktopState, item_id: ItemId, tag_id: TagId) {
    if state.reject_if_item_edit_blocked("confirm tags") {
        return;
    }
    // Write first: a failed save must not leave the chip looking confirmed.
    if state.live_library.is_some() {
        let Some(name) = state.tag_catalog.get(&tag_id).map(|info| info.name.clone()) else {
            return;
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if !state.persist(|lib| lib.add_tag(item_id, &name, now_ms)) {
            return;
        }
        state.refresh_tag_recursive_counts();
    }
    if let Some(item) = state
        .selected_item_detail
        .as_mut()
        .filter(|i| i.id == item_id)
    {
        for tag in &mut item.tags {
            if tag.tag_id == tag_id {
                tag.suggested = false;
            }
        }
        if state.tag_popup.target.is_some() {
            state.refresh_tag_popup_cache();
        }
    }
}

fn reject_tag(state: &mut DesktopState, tag_id: TagId) {
    if state.hovered_suggested_tag == Some(tag_id) {
        state.hovered_suggested_tag = None;
    }
    if let Some(item_id) = state.selected_item_detail.as_ref().map(|item| item.id)
        && !state.reject_if_item_edit_blocked("reject tags")
    {
        state.apply_item_remove_tag(item_id, tag_id);
    }
}

fn accept_all_suggested(state: &mut DesktopState) {
    state.hovered_suggested_tag = None;
    if state.reject_if_item_edit_blocked("confirm tags") {
        return;
    }
    let Some(item_id) = state.selected_item_detail.as_ref().map(|item| item.id) else {
        return;
    };
    let suggested: Vec<TagId> = state
        .selected_item_detail
        .as_ref()
        .map(|item| {
            item.tags
                .iter()
                .filter(|tag| tag.suggested)
                .map(|tag| tag.tag_id)
                .collect()
        })
        .unwrap_or_default();
    for tag_id in suggested {
        confirm_suggested_tag(state, item_id, tag_id);
    }
}

/// The provenance line below the tag chips: the fixture's explicit label, otherwise one line per
/// distinct source among the suggested tags.
fn provenance_line(extra: Option<&InspectorExtraMeta>, item: &Item) -> Option<String> {
    if let Some(label) = extra.and_then(|extra| extra.provenance_label.as_deref()) {
        return Some(label.to_string());
    }
    let suggested: Vec<&TagAssignment> = item.tags.iter().filter(|tag| tag.suggested).collect();
    provenance_lines(&suggested).into_iter().next()
}

/// One provenance line per distinct source among the suggested tags:
/// `"ai:wd3-v1 · 88% · 2 tags"`.
fn provenance_lines(suggested: &[&TagAssignment]) -> Vec<String> {
    let mut lines: Vec<(String, f32, usize)> = Vec::new();
    for tag in suggested {
        let source = tag.provenance.source.as_str();
        let pct = tag
            .provenance
            .confidence_bps
            .map_or(0.0, |bps| f32::from(bps) / 100.0);
        if let Some(entry) = lines.iter_mut().find(|(s, _, _)| s == source) {
            entry.1 = entry.1.max(pct);
            entry.2 += 1;
        } else {
            lines.push((source.to_string(), pct, 1));
        }
    }
    lines
        .into_iter()
        .map(|(source, pct, count)| {
            if count > 1 {
                format!("{source} · {pct:.0}% · {count} tags")
            } else {
                format!("{source} · {pct:.0}%")
            }
        })
        .collect()
}

// ── Docked action bar ───────────────────────────────────────────────────────────────────────

/// 34 pt docked action strip on the window's bottom hairline: expand to the viewer, copy the real
/// path, reveal it in Explorer/Finder, open it in the default app, favourite and trash.
fn actions_bar(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let item = state.selected_item_detail.as_ref();
    let item_id = item.map(|item| item.id);
    let favourite = item.is_some_and(|item| item.favourite);
    let is_bookmark = state
        .selected_item
        .is_some_and(|id| crate::bookmark_preview::is_bookmark_item(state, id));
    let heart: &'static rune::Icon = if favourite {
        &assets::HEART_FILLED
    } else {
        &assets::HEART_OUTLINE
    };

    row()
        .key("inspector-actions")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .px(8.0)
        .center_y()
        .justify_between()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(action_button(
            "inspector-similar",
            "Expand to Viewer",
            &assets::FULLSCREEN_ENTER,
            theme,
            theme.text_secondary,
            |state: &mut DesktopState, _tx: &mut Tx| {
                if let Some(id) = state.selected_item {
                    state.open_viewer_pointer(id);
                }
            },
        ))
        .child(action_button(
            "inspector-copy",
            "Copy path",
            &assets::COPY,
            theme,
            theme.text_secondary,
            copy_item_path,
        ))
        .child(action_button(
            "inspector-folder",
            "Reveal in Folder",
            &assets::FOLDER_OPEN,
            theme,
            theme.text_secondary,
            reveal_item_path,
        ))
        .child(action_button(
            "inspector-export",
            if is_bookmark {
                "Open in Browser"
            } else {
                "Open File"
            },
            &assets::EXTERNAL_LINK,
            theme,
            theme.text_secondary,
            open_item_path,
        ))
        .child(action_button(
            "inspector-export-selection",
            "Export…",
            &assets::EXPORT,
            theme,
            theme.text_secondary,
            |state: &mut DesktopState, _tx: &mut Tx| {
                if state.selection_count() == 0 {
                    state.status_toast = Some("Select items to export".to_string());
                } else {
                    state.open_dialog(crate::dialogs::Dialog::Export);
                }
            },
        ))
        .child(action_button(
            "inspector-fav",
            "Toggle favorite",
            heart,
            theme,
            if favourite {
                theme.destructive
            } else {
                theme.text_secondary
            },
            move |state: &mut DesktopState, _tx: &mut Tx| {
                if let Some(id) = item_id {
                    toggle_favourite(state, id);
                }
            },
        ))
        .child(if state.trash_view {
            action_button(
                "inspector-restore",
                "Restore from Trash",
                &assets::UNDO,
                theme,
                theme.accent,
                move |state: &mut DesktopState, _tx: &mut Tx| {
                    if state.reject_if_item_edit_blocked("restore items") {
                        return;
                    }
                    if let Some(id) = item_id {
                        state.apply_items_restore(&[id]);
                        state.status_toast = Some("Restored from the Trash".to_string());
                    }
                },
            )
        } else {
            action_button(
                "inspector-delete",
                "Move to Suzaku Trash",
                &assets::TRASH,
                theme,
                theme.text_secondary,
                move |state: &mut DesktopState, _tx: &mut Tx| {
                    if state.reject_if_item_edit_blocked("move items to the Trash") {
                        return;
                    }
                    if let Some(id) = item_id {
                        state.apply_item_trash(id);
                    }
                },
            )
        })
}

/// The docked strip while a folder / set is described: open every item, and reveal the set's
/// cover on disk when one has been resolved.
fn folder_actions_bar(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let folder_id = state.active_folder;
    if folder_id.is_some_and(|id| state.is_folder_locked(id)) {
        return row()
            .key("inspector-footer-empty")
            .w_full()
            .h(STATUS_BAR_HEIGHT)
            .border_sides([1.0, 0.0, 0.0, 0.0], theme.border);
    }
    let cover = folder_id
        .and_then(|id| state.folder_meta.get(&id))
        .and_then(|meta| meta.cover_path.clone());

    let mut bar = row()
        .key("inspector-actions")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .px(8.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(action_button(
            "inspector-folder-open",
            "Open all items",
            &assets::FOLDER_OPEN,
            theme,
            theme.text_secondary,
            move |state: &mut DesktopState, _tx: &mut Tx| {
                if let Some(id) = folder_id {
                    open_folder_items(state, id);
                }
            },
        ));
    if let Some(path) = cover {
        bar = bar.child(action_button(
            "inspector-folder-reveal",
            "Reveal the set cover in Explorer",
            &assets::EXTERNAL_LINK,
            theme,
            theme.text_secondary,
            move |state: &mut DesktopState, tx: &mut Tx| match tx.reveal_path(&path) {
                Ok(()) => state.status_toast = Some(format!("Revealed {}", path.display())),
                Err(_) => {
                    state.status_toast = Some("This file cannot be revealed".to_string());
                }
            },
        ));
    }
    bar.child(el().grow(1.0))
}

fn action_button(
    key: &'static str,
    label: &'static str,
    glyph: &'static rune::Icon,
    theme: &PhoenixTheme,
    color: Color,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .size(28.0, 28.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .press_scale(0.96)
        .hover_fill(theme.hover)
        .on_press(on_press)
        .child(icon(glyph, 17.0).color(color))
}

/// The real file path shown to the user: the resolved original, else the cached media path, else
/// the item's filename so Copy always has something useful to put on the clipboard.
fn item_path_or_name(state: &DesktopState) -> String {
    if let Some(id) = state.selected_item
        && let Some(path) = state.item_original_path(id)
    {
        return path.display().to_string();
    }
    state
        .selected_item_detail
        .as_ref()
        .map(|item| format!("{}.{}", item.name, item.ext))
        .unwrap_or_default()
}

/// Copies the real file path to the OS clipboard and confirms it in the status toast.
fn copy_item_path(state: &mut DesktopState, tx: &mut Tx) {
    let text = item_path_or_name(state);
    if text.is_empty() {
        return;
    }
    tx.copy(text.clone());
    state.status_toast = Some(format!("Copied {text}"));
}

/// Reveals the real file in Windows Explorer / Finder.
fn reveal_item_path(state: &mut DesktopState, tx: &mut Tx) {
    let Some(path) = state
        .selected_item
        .and_then(|id| state.item_original_path(id))
    else {
        return;
    };
    match tx.reveal_path(&path) {
        Ok(()) => state.status_toast = Some(format!("Revealed {}", path.display())),
        Err(_) => state.status_toast = Some("This file cannot be revealed".to_string()),
    }
}

/// Opens the selected item in the OS default application (or browser for `.url` bookmarks),
/// enforcing locked-folder privacy and strict `http://`/`https://` URL validation.
fn open_item_path(state: &mut DesktopState, tx: &mut Tx) {
    let Some(id) = state.selected_item else {
        return;
    };
    if state.is_locked() || state.reject_if_item_locked(id, "open this item") {
        return;
    }
    if crate::bookmark_preview::is_bookmark_item(state, id) {
        crate::viewer::open_item_external(state, tx, id);
        return;
    }
    let Some(path) = state.item_original_path(id) else {
        return;
    };
    if crate::bookmark_preview::path_is_url_file(&path) {
        crate::bookmark_preview::open_bookmark_in_browser(state, tx, id);
        return;
    }
    match tx.open_path(&path) {
        Ok(()) => state.status_toast = Some(format!("Opening {}", path.display())),
        Err(_) => state.status_toast = Some("This file cannot be opened".to_string()),
    }
}

// ── Inline video preview ─────────────────────────────────────────────────────────────────────

/// The inspector preview's own `rune::Player` for a selected video.
struct InspectorVideoSession {
    item_id: ItemId,
    path: PathBuf,
    player: Player,
    /// Effective mute applied to the player.
    muted: bool,
}

thread_local! {
    /// Live inline preview player. Never runs alongside a viewer (which owns playback while
    /// open), so there is never duplicate audio or decode contention.
    static INSPECTOR_VIDEO_PLAYER: RefCell<Option<InspectorVideoSession>> =
        const { RefCell::new(None) };
    /// The preview's own mute (starts muted, like a hover preview); Global Mute overrides it.
    static INSPECTOR_MUTED: Cell<bool> = const { Cell::new(true) };
    /// Player state / playing flag seen by the last poll, so a change (loaded, failed, ended)
    /// repaints the preview once.
    static INSPECTOR_LAST_SEEN: Cell<Option<(u8, bool)>> = const { Cell::new(None) };
}

/// Compact fingerprint of a player state for change detection.
fn player_state_tag(state: &PlayerState) -> u8 {
    match state {
        PlayerState::Loading => 0,
        PlayerState::Ready => 1,
        PlayerState::Playing => 2,
        PlayerState::Ended => 3,
        PlayerState::Failed(_) => 4,
        _ => 5,
    }
}

/// Effective mute for the inspector preview: Global Mute or the preview's own mute.
pub fn inspector_video_muted(state: &DesktopState) -> bool {
    state.prefs.video_global_mute || INSPECTOR_MUTED.with(Cell::get)
}

/// Stops and releases the inspector's inline video player.
pub fn stop_inspector_video_player() {
    INSPECTOR_VIDEO_PLAYER.with(|slot| {
        if let Some(old) = slot.borrow_mut().take() {
            old.player.pause();
        }
    });
    INSPECTOR_LAST_SEEN.with(|c| c.set(None));
}

/// Whether the inline player is attached (to any item).
#[cfg(test)]
pub fn inspector_video_active() -> bool {
    inspector_video_attached()
}

/// The selected single video the inspector preview should play, if any: the inspector is open
/// on one item, no viewer is open, the session is live (`waker`) and a path is already resolved
/// in memory (never runs synchronous SQLite or disk scans on the UI thread during `view()`).
fn inspector_video_target(state: &DesktopState) -> Option<(ItemId, PathBuf)> {
    if state.any_viewer_open() || InspectorMode::of(state) != InspectorMode::Item {
        return None;
    }
    let item = state
        .selected_item_detail
        .as_ref()
        .filter(|it| it.kind == MediaKind::Video)?;
    state.waker.as_ref()?;
    let path = state
        .inspector_extra
        .as_ref()
        .and_then(|e| e.original_path.clone())
        .or_else(|| {
            state
                .live_library
                .is_none()
                .then(|| state.item_media_paths.get(&item.id).map(|(p, _)| p.clone()))
                .flatten()
        })?;
    Some((item.id, path))
}

/// Attaches the inline player to the selected video (muted by default, looping, playing) or
/// stops it when the selection is not a playable video or any viewer is open.
fn sync_inspector_video(state: &DesktopState) {
    let Some((item_id, path)) = inspector_video_target(state) else {
        stop_inspector_video_player();
        return;
    };
    let Some(waker) = state.waker.clone() else {
        return;
    };
    let muted = inspector_video_muted(state);
    INSPECTOR_VIDEO_PLAYER.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(sess) = guard
            .as_mut()
            .filter(|s| s.item_id == item_id && s.path == path)
        {
            if sess.muted != muted {
                sess.muted = muted;
                sess.player.set_muted(muted);
            }
            return;
        }
        // Only check `is_file()` once when attaching a new session (in live mode `detail_worker`
        // already verified the file on disk; in demo/test mode skip missing placeholder paths).
        if state.live_library.is_none() && !path.is_file() {
            if let Some(old) = guard.take() {
                old.player.pause();
            }
            INSPECTOR_LAST_SEEN.with(|c| c.set(None));
            return;
        }
        if let Some(old) = guard.take() {
            old.player.pause();
        }
        let player = Player::file(&path);
        player.set_waker(waker);
        player.set_looping(true);
        player.set_muted(muted);
        player.set_volume(state.prefs.video_volume.clamp(0.0, 1.0));
        player.play();
        *guard = Some(InspectorVideoSession {
            item_id,
            path,
            player,
            muted,
        });
    });
}

/// Poll-side guard (called every main poll): stops the inline player as soon as a viewer opens,
/// the inspector closes or the selection moves off the playing clip. Returns `true` once when
/// the live player's state or playing flag changed, so the preview repaints (the poster gives
/// way to the picture once it loads).
pub fn tick_inspector_video(state: &DesktopState) -> bool {
    let keep = state.inspector_docked()
        && !state.any_viewer_open()
        && InspectorMode::of(state) == InspectorMode::Item
        && INSPECTOR_VIDEO_PLAYER.with(|slot| {
            slot.borrow().as_ref().is_none_or(|s| {
                state
                    .selected_item_detail
                    .as_ref()
                    .is_some_and(|it| it.id == s.item_id && it.kind == MediaKind::Video)
            })
        });
    if !keep {
        let had = inspector_video_attached();
        stop_inspector_video_player();
        return had;
    }
    let seen = INSPECTOR_VIDEO_PLAYER.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|s| (player_state_tag(&s.player.state()), s.player.is_playing()))
    });
    INSPECTOR_LAST_SEEN.with(|c| c.replace(seen) != seen)
}

fn inspector_video_attached() -> bool {
    INSPECTOR_VIDEO_PLAYER.with(|slot| slot.borrow().is_some())
}

/// Re-applies Global Mute / volume to the inline player after a prefs change.
pub fn apply_inspector_video_prefs(state: &DesktopState) {
    let muted = inspector_video_muted(state);
    let volume = state.prefs.video_volume.clamp(0.0, 1.0);
    INSPECTOR_VIDEO_PLAYER.with(|slot| {
        if let Some(sess) = slot.borrow_mut().as_mut() {
            if sess.muted != muted {
                sess.muted = muted;
                sess.player.set_muted(muted);
            }
            sess.player.set_volume(volume);
        }
    });
}

/// Toggles the inline preview's mute. Unmuting also lifts Global Mute (persisted) so the
/// unmute is heard at once.
pub fn toggle_inspector_video_mute(state: &mut DesktopState) {
    let next = !inspector_video_muted(state);
    INSPECTOR_MUTED.with(|c| c.set(next));
    let mut prefs_dirty = false;
    if !next && state.prefs.video_global_mute {
        state.prefs.video_global_mute = false;
        prefs_dirty = true;
    }
    if !next && state.prefs.video_volume <= 0.01 {
        state.prefs.video_volume = 0.75;
        prefs_dirty = true;
    }
    if prefs_dirty {
        state.save_prefs();
    }
    apply_inspector_video_prefs(state);
    state.status_toast_filter = None;
    state.status_toast = Some(if next {
        "Preview muted".to_string()
    } else {
        "Preview unmuted".to_string()
    });
}

/// Plays or pauses the inline preview; without a live player (file still resolving, headless)
/// it opens the selected clip in the viewer instead.
pub(crate) fn toggle_inspector_video_playback(state: &mut DesktopState, item_id: ItemId) {
    let handled = INSPECTOR_VIDEO_PLAYER.with(|slot| {
        let guard = slot.borrow();
        let Some(sess) = guard.as_ref().filter(|s| {
            s.item_id == item_id && !matches!(s.player.state(), PlayerState::Failed(_))
        }) else {
            return false;
        };
        if sess.player.is_playing() {
            sess.player.pause();
        } else {
            sess.player.play();
        }
        true
    });
    if !handled {
        state.open_viewer_pointer(item_id);
    }
}

/// The inline player for `item_id` and its state, when attached.
fn inspector_player_for(item_id: ItemId) -> Option<(Player, PlayerState, bool)> {
    INSPECTOR_VIDEO_PLAYER.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|s| s.item_id == item_id)
            .map(|s| (s.player.clone(), s.player.state(), s.player.is_playing()))
    })
}

/// Compact bottom bar over a video preview: play/pause, mute and Open in Default Player. It
/// swallows presses so nothing reaches the preview frame beneath.
fn inspector_video_bar(item_id: ItemId, playing: bool, muted: bool, theme: &PhoenixTheme) -> El {
    let btn = |key: &'static str, label: &'static str, glyph: &'static rune::Icon| -> El {
        el().key(key)
            .size(26.0, 24.0)
            .radius(5.0)
            .center()
            .role("button")
            .label(label)
            .help(label)
            .focusable(true)
            .press_scale(0.96)
            .hover_fill(rgba(255, 255, 255, 0.16))
            .child(icon(glyph, 13.0).color(theme.on_scrim))
    };
    row()
        .key("inspector-video-bar")
        .pin(Some(8.0), None, Some(8.0), Some(8.0))
        .h(30.0)
        .px(4.0)
        .gap(2.0)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .fill(rgba(12, 13, 18, 0.72))
        .backdrop_blur(16.0)
        .border(1.0, rgba(255, 255, 255, 0.12))
        .on_press(|_s: &mut DesktopState| {})
        .child(
            btn(
                "inspector-video-play",
                if playing {
                    "Pause preview"
                } else {
                    "Play preview"
                },
                if playing {
                    &assets::PAUSE_FILLED
                } else {
                    &assets::PLAY_FILLED
                },
            )
            .on_press(move |s: &mut DesktopState| toggle_inspector_video_playback(s, item_id)),
        )
        .child(
            btn(
                "inspector-video-mute",
                if muted {
                    "Unmute preview"
                } else {
                    "Mute preview"
                },
                if muted {
                    &assets::VOLUME_OFF
                } else {
                    &assets::VOLUME_ON
                },
            )
            .on_press(toggle_inspector_video_mute),
        )
        .child(el().grow(1.0))
        .child(
            btn(
                "inspector-video-external",
                "Open in Default Player",
                &assets::EXTERNAL_LINK,
            )
            .on_press(open_item_path),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{EagleId, Folder, FolderId, MediaKind, Provenance};
    use rune::{Env, Mods, Runtime};

    /// Mounts the panel the way the app does: a dock row beside the grid, so the panel keeps its
    /// declared width instead of being stretched to the test window.
    fn view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        let theme = PhoenixTheme::for_mode(state.dark);
        row().key("test-dock").h_full().child(inspector_view(
            state,
            &theme,
            cx,
            state.inspector_width,
        ))
    }

    fn provenance(source: &str, confidence_bps: Option<u16>) -> Provenance {
        Provenance {
            source: source.to_string(),
            updated_at_ms: 0,
            confidence_bps,
        }
    }

    fn sample_item() -> Item {
        Item {
            id: phoenix_core::ItemId(7),
            eagle_id: EagleId("EAGLEID0000000".to_string()),
            name: "mira_maidcat_015".to_string(),
            ext: "jpg".to_string(),
            kind: MediaKind::Image,
            size_bytes: 15 * 1024 * 1024,
            width: 2160,
            height: 3840,
            duration_ms: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            rating: 3,
            content_rating: ContentRating::Safe,
            favourite: true,
            seen: true,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: vec![FolderId(1), FolderId(2)],
            tags: vec![
                TagAssignment {
                    tag_id: TagId(1),
                    suggested: false,
                    provenance: provenance("user", None),
                },
                TagAssignment {
                    tag_id: TagId(2),
                    suggested: false,
                    provenance: provenance("user", None),
                },
                TagAssignment {
                    tag_id: TagId(11),
                    suggested: true,
                    provenance: provenance("ai:wd3-v1", Some(8780)),
                },
                TagAssignment {
                    tag_id: TagId(12),
                    suggested: true,
                    provenance: provenance("ai:wd3-v1", Some(7100)),
                },
            ],
            palettes: vec![
                ColorSwatch {
                    r: 217,
                    g: 215,
                    b: 212,
                    ratio: 0.34,
                    oklab_bin: 1,
                },
                ColorSwatch {
                    r: 185,
                    g: 182,
                    b: 178,
                    ratio: 0.24,
                    oklab_bin: 2,
                },
                ColorSwatch {
                    r: 38,
                    g: 50,
                    b: 84,
                    ratio: 0.12,
                    oklab_bin: 3,
                },
            ],
            eagle_extra_json: None,
        }
    }

    fn extra_meta() -> InspectorExtraMeta {
        InspectorExtraMeta {
            parent_folder: Some(("Travel".to_string(), 5214)),
            character: Some(("Chocola".to_string(), 1902)),
            series: Some(("Nekopara".to_string(), 6377)),
            folder_name: Some(("Kyoto".to_string(), 66)),
            date_label: Some("30 Nov 2026".to_string()),
            similar_paths: Vec::new(),
            similar_items: Vec::new(),
            similar_more_count: 45,
            total_tag_count: 34,
            other_tags_label: Some("Other (Pose, Setting, Medium) · 27".to_string()),
            provenance_label: Some("wd3-v1 · 2 Dec 2026".to_string()),
            ..InspectorExtraMeta::default()
        }
    }

    fn state_with_item() -> DesktopState {
        DesktopState {
            selected_item: Some(phoenix_core::ItemId(7)),
            selected_item_detail: Some(sample_item()),
            ..DesktopState::default()
        }
    }

    /// Window-list row for the prev/next caret test.
    fn summary(id: u32, name: &str) -> phoenix_protocol::ItemSummary {
        phoenix_protocol::ItemSummary {
            id: phoenix_core::ItemId(id),
            name: name.to_string(),
            ext: "jpg".to_string(),
            kind: MediaKind::Image,
            size_bytes: 1_048_576,
            width: 2160,
            height: 3840,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: true,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    /// Two-item batch selection over the window list.
    fn multi_state(ids: &[u32]) -> DesktopState {
        let items: Vec<_> = ids
            .iter()
            .map(|id| summary(*id, &format!("mira_maidcat_{id:03}")))
            .collect();
        DesktopState {
            multi_selection: items.iter().map(|item| item.id).collect(),
            store: crate::item_store::ItemStore::from_items(items),
            ..DesktopState::default()
        }
    }

    #[test]
    fn formats_byte_sizes_human_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(15 * 1024 * 1024), "15.0 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn formats_durations_as_mm_ss() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(34_000), "0:34");
        assert_eq!(format_duration(2 * 60_000 + 5_000), "2:05");
    }

    #[test]
    fn palette_shares_are_proportional_and_fill_the_bar() {
        let shares = palette_shares(&[0.34, 0.24, 0.12]);
        let sum: f32 = shares.iter().sum();
        assert!(
            (sum - 1000.0).abs() < 0.01,
            "shares cover the whole bar: {sum}"
        );
        assert!((shares[0] / shares[1] - 0.34 / 0.24).abs() < 1e-3);
        assert!((shares[0] / shares[2] - 0.34 / 0.12).abs() < 1e-3);

        assert!(palette_shares(&[]).is_empty());
        let even = palette_shares(&[0.0, 0.0, 0.0]);
        assert_eq!(even.len(), 3);
        let even_sum: f32 = even.iter().sum();
        assert!(
            (even_sum - 1000.0).abs() < 0.01,
            "flat palettes split evenly"
        );
        assert_eq!(even[0], even[1]);

        let clamped = palette_shares(&[1.0, -0.5]);
        assert!((clamped[1]).abs() < 1e-3, "negative ratios take no space");
    }

    #[test]
    fn colour_bar_segments_fill_the_bar_proportionally() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (bar, _) = rt.presented("palette-strip").expect("palette bar");
        for index in 0..3 {
            let (swatch, _) = rt
                .presented(&format!("palette-swatch-{index}"))
                .unwrap_or_else(|| panic!("palette-swatch-{index} presented"));
            assert!(
                (swatch[2] - 16.0).abs() < 0.5 && (swatch[3] - 16.0).abs() < 0.5,
                "tactile circular swatch dot is 16x16: {swatch:?}"
            );
            assert!(
                swatch[0] >= bar[0] - 0.5 && swatch[0] + swatch[2] <= bar[0] + bar[2] + 0.5,
                "swatch dot {index} stays inside capsule {bar:?}"
            );
        }
    }

    #[test]
    fn colour_bar_segments_toggle_the_colour_filter() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (x, y) = rt.find("palette-swatch-1").expect("palette-swatch-1");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.filter.oklab_bins, vec![2]);

        let (x, y) = rt.find("palette-swatch-1").expect("palette-swatch-1");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.filter.oklab_bins.is_empty());
    }

    #[test]
    fn renders_empty_state_headless() {
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(DesktopState::default(), view, (380.0, 700.0), env);
        rt.frame(0.0);
        assert!(rt.presented("inspector").is_some());
        assert!(rt.presented("inspector-empty").is_some());
    }

    #[test]
    fn renders_multi_select_summary_headless() {
        let mut state = DesktopState::default();
        state.multi_selection.insert(phoenix_core::ItemId(1));
        state.multi_selection.insert(phoenix_core::ItemId(2));
        state.multi_selection.insert(phoenix_core::ItemId(9));
        let mut rt = Runtime::new(state, view, (380.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("multi-summary").is_some());
        assert!(rt.presented("multi-items").is_some());
        assert!(rt.presented("multi-size").is_some());
        let title = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("multi-title"))
            .expect("batch title");
        assert_eq!(title.text.as_deref(), Some("3 items selected"));
    }

    #[test]
    fn multi_selection_takes_precedence_over_single_item_details() {
        let mut state = DesktopState::default();
        state.multi_selection.insert(phoenix_core::ItemId(1));
        state.multi_selection.insert(phoenix_core::ItemId(2));
        state.selected_item = Some(phoenix_core::ItemId(7));
        state.selected_item_detail = Some(sample_item());

        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(
            rt.presented("multi-summary").is_some(),
            "summary wins over details"
        );
        assert!(
            rt.presented("stage").is_none(),
            "single-item panel is hidden"
        );

        // A lone selection plus details still renders the single-item panel.
        let mut lone = DesktopState::default();
        lone.multi_selection.insert(phoenix_core::ItemId(1));
        lone.selected_item = Some(phoenix_core::ItemId(7));
        lone.selected_item_detail = Some(sample_item());
        let mut rt = Runtime::new(lone, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("stage").is_some());
        assert!(rt.presented("multi-summary").is_none());
    }

    #[test]
    fn header_clears_the_caption_buttons_only_while_it_is_the_rightmost_pane() {
        const CAPTION: f32 = 138.0;
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = CAPTION;
        insets.height = TOOLBAR_HEIGHT;
        let width = PANEL_WIDTH;

        let run = |state: DesktopState| {
            let mut rt = Runtime::new(state, view, (width, 900.0), Env::new(true, 1.0));
            rt.set_chrome_insets(insets);
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
            rt
        };
        let right_edge = |rt: &Runtime<DesktopState>, key: &str| {
            let rect = rt.presented(key).expect("header control").0;
            rect[0] + rect[2]
        };

        // Rightmost: nothing inside the top titlebar band overlaps the caption buttons, EVEN with
        // a 7-digit library counter (`90 / 1,508,099`)! The counter & carets sit cleanly below.
        let mut big = state_with_item();
        big.total_items = 1_508_099;
        let rt = run(big);
        for key in ["inspector-position", "inspector-prev", "inspector-next"] {
            let rect = rt.presented(key).expect("nav control").0;
            let clears_horizontally = rect[0] + rect[2] <= width - CAPTION + 0.5;
            let clears_vertically = rect[1] >= TOOLBAR_HEIGHT - 0.5;
            assert!(
                clears_horizontally || clears_vertically,
                "{key} rect {rect:?} collides with caption buttons ({}..{width}, 0..{TOOLBAR_HEIGHT})",
                width - CAPTION,
            );
        }

        // With the assistant docked beside it, the assistant owns the window edge.
        let mut docked = state_with_item();
        docked.assistant_open = true;
        let rt = run(docked);
        assert!(right_edge(&rt, "inspector-next") > width - CAPTION);

        // Empty header space moves the window; the carets keep their presses.
        let mut rt = run(state_with_item());
        let (x, y) = rt.find("inspector-header").expect("inspector header");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        if cfg!(all(unix, not(target_os = "macos"))) {
            rt.pointer_move(x + 10.0, y);
        }
        assert_eq!(rt.take_titlebar_action(), Some(rune::TitlebarAction::Drag));
        rt.pointer_up(x, y);
        rt.frame(0.0);
        let (x, y) = rt.find("inspector-next").expect("next caret");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        assert_eq!(rt.take_titlebar_action(), None);
        rt.pointer_up(x, y);
    }

    #[test]
    fn desktop_shell_is_flush_and_uses_the_global_chrome_heights() {
        assert_eq!(PANEL_WIDTH, 320.0, "docked inspector width");
        assert_eq!(TOOLBAR_HEIGHT, 44.0);
        assert_eq!(STATUS_BAR_HEIGHT, 34.0);

        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (panel, _) = rt.presented("inspector").expect("inspector panel");
        assert!(
            (panel[2] - PANEL_WIDTH).abs() < 0.5,
            "panel renders at the declared {PANEL_WIDTH} pt: {}",
            panel[2]
        );

        let (head, _) = rt.presented("inspector-header").expect("inspector header");
        assert!(
            (head[3] - TOOLBAR_HEIGHT).abs() < 0.5,
            "header rides the 42 pt toolbar hairline: {}",
            head[3]
        );
        assert!(
            (head[1] - panel[1]).abs() < 0.5,
            "header is flush with the top of the pane"
        );

        let (actions, _) = rt.presented("inspector-actions").expect("action bar");
        assert!(
            (actions[3] - STATUS_BAR_HEIGHT).abs() < 0.5,
            "action bar rides the 34 pt status hairline: {}",
            actions[3]
        );
        assert!(
            (actions[1] + actions[3] - panel[1] - panel[3]).abs() < 0.5,
            "action bar is docked to the bottom of the pane"
        );

        let (stage, _) = rt.presented("stage").expect("preview frame");
        // The demo item has no media file: the preview collapses to the compact banner.
        assert!(
            (stage[3] - MISSING_PREVIEW_HEIGHT).abs() < 0.5,
            "a missing preview is a {MISSING_PREVIEW_HEIGHT} pt banner: {}",
            stage[3]
        );
        assert!(
            (stage[2] - (panel[2] - 12.0 - SCROLL_GUTTER)).abs() < 0.5,
            "preview spans the body insets (12 pt + scrollbar gutter): {} of {}",
            stage[2],
            panel[2]
        );
    }

    /// The crisp icon buttons: 26 pt header carets, an 18 pt star, 28 pt action buttons.
    #[test]
    fn icon_buttons_are_large_and_crisp() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        for key in ["inspector-prev", "inspector-next", "inspector-expand"] {
            let (rect, _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("{key} presented"));
            assert!(
                (rect[2] - 26.0).abs() < 0.5 && (rect[3] - 26.0).abs() < 0.5,
                "{key} is a 26 pt button: {} x {}",
                rect[2],
                rect[3]
            );
        }
        let (star, _) = rt.presented("rating-star-0").expect("star button");
        assert!(
            (star[2] - 18.0).abs() < 0.5 && (star[3] - 18.0).abs() < 0.5,
            "stars sit in 18 pt buttons: {} x {}",
            star[2],
            star[3]
        );
        for key in [
            "inspector-similar",
            "inspector-copy",
            "inspector-folder",
            "inspector-export",
            "inspector-fav",
            "inspector-delete",
        ] {
            let (rect, _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("{key} presented"));
            assert!(
                (rect[2] - 28.0).abs() < 0.5 && (rect[3] - 28.0).abs() < 0.5,
                "{key} is a 28 pt action button: {} x {}",
                rect[2],
                rect[3]
            );
        }
    }

    #[test]
    fn tag_labels_resolve_names_from_catalog_and_fall_back_to_ids() {
        let mut catalog = TagCatalog::default();
        catalog.names.insert(TagId(3), "maid".to_string());

        let resolved = TagAssignment {
            tag_id: TagId(3),
            suggested: false,
            provenance: provenance("user", None),
        };
        let unresolved = TagAssignment {
            tag_id: TagId(11),
            suggested: true,
            provenance: provenance("ai:wd3-v1", Some(8780)),
        };

        assert_eq!(tag_label(&resolved, &catalog), "maid");
        assert_eq!(tag_label(&unresolved, &catalog), "#11");
        assert_eq!(tag_label(&unresolved, &TagCatalog::default()), "#11");
    }

    #[test]
    fn renders_populated_item_with_palette_and_suggested_tags_headless() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        for key in [
            "inspector",
            "inspector-header",
            "inspector-prev",
            "inspector-next",
            "stage",
            "fmt-badge",
            "inspector-expand",
            "palette-strip",
            "palette-swatch-0",
            "palette-swatch-2",
            "meta-name",
            "meta-line",
            "rating-star-0",
            "rating-star-4",
            "kv-content-rating",
            "kv-favourite",
            "kv-seen",
            "kv-folders",
            "tag-1",
            "suggested-tag-0",
            "suggested-tag-1",
            "tag-accept-0",
            "tag-provenance-0",
            "inspector-actions",
            "inspector-fav",
        ] {
            assert!(rt.presented(key).is_some(), "{key} presented");
        }
    }

    /// Every single-line pill, badge and chip centres its label vertically (the text box centre
    /// sits within half a point of the control's centre).
    #[test]
    fn single_line_controls_center_their_label_vertically() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let elements = rt.elements();
        for key in ["fmt-badge", "kv-content-rating", "tag-accept-all", "tag-0"] {
            let (outer, _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("{key} presented"));
            let path = elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .map(|e| e.path.clone())
                .unwrap_or_else(|| panic!("{key} has a path"));
            let label = elements
                .iter()
                .find(|e| e.text.is_some() && e.path.starts_with(&format!("{path}/")))
                .unwrap_or_else(|| panic!("{key} has a text label"));
            let outer_center = outer[1] + outer[3] / 2.0;
            let label_center = label.rect[1] + label.rect[3] / 2.0;
            assert!(
                (label_center - outer_center).abs() <= 0.5,
                "{key} label is off centre by {:.2}pt",
                label_center - outer_center
            );
        }
    }

    #[test]
    fn accept_all_is_a_quiet_compact_button_on_the_tags_header() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (head, _) = rt.presented("tags-head").expect("tags header");
        let (button, _) = rt.presented("tag-accept-all").expect("accept all button");
        assert!(
            (button[3] - 20.0).abs() < 0.5,
            "the accept button is a compact desktop chip: height {}",
            button[3]
        );
        assert!(
            button[2] < head[2] * 0.5,
            "the accept button no longer stretches the full width: {} of {}",
            button[2],
            head[2]
        );
        assert!(
            (button[1] + button[3] / 2.0 - (head[1] + head[3] / 2.0)).abs() < 1.0,
            "the accept button rides on the Tags header row"
        );
        assert!(
            button[0] + button[2] <= head[0] + head[2] + 0.5,
            "the accept button is right-aligned inside the header row"
        );
    }

    #[test]
    fn rating_stars_and_tag_accept_reject_mutate_state() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        // The fifth star sets rating 5; a lower filled star still sets its own value (3), and
        // clicking the highest filled star again clears the rating to 0.
        let (x, y) = rt.find("rating-star-4").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 5);

        let (x, y) = rt.find("rating-star-2").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(
            rt.state.selected_item_detail.as_ref().unwrap().rating,
            3,
            "a filled star below the highest still sets its own value"
        );

        let (x, y) = rt.find("rating-star-4").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 5);

        let (x, y) = rt.find("rating-star-4").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(
            rt.state.selected_item_detail.as_ref().unwrap().rating,
            0,
            "clicking the highest filled star clears the rating"
        );

        // A single filled star behaves the same way: it sets 1, then clears to 0.
        let (x, y) = rt.find("rating-star-0").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 1);

        let (x, y) = rt.find("rating-star-0").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 0);

        // Reject the first suggested tag.
        let (x, y) = rt.find("tag-reject-0").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        let tags = &rt.state.selected_item_detail.as_ref().unwrap().tags;
        assert_eq!(tags.len(), 3);
        assert!(tags.iter().all(|t| t.tag_id != TagId(11)));

        // Accept the remaining suggested tag; it becomes confirmed.
        let (x, y) = rt.find("tag-accept-0").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        let tags = &rt.state.selected_item_detail.as_ref().unwrap().tags;
        assert_eq!(tags.len(), 3);
        assert!(
            tags.iter()
                .filter(|t| t.tag_id == TagId(12))
                .all(|t| !t.suggested),
            "accepted tag is no longer suggested"
        );
    }

    #[test]
    fn favourite_action_toggles_the_item() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.state.selected_item_detail.as_ref().unwrap().favourite);

        let (x, y) = rt.find("inspector-fav").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(!rt.state.selected_item_detail.as_ref().unwrap().favourite);
    }

    #[test]
    fn rating_star_labels_describe_set_and_clear() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let labels: Vec<(String, String)> = rt
            .elements()
            .into_iter()
            .filter_map(|element| {
                let key = element.key?;
                key.starts_with("rating-star-")
                    .then(|| (key, element.label.unwrap_or_default()))
            })
            .collect();

        let label = |key: &str| {
            labels
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, label)| label.as_str())
                .unwrap_or_else(|| panic!("{key} has a label"))
        };
        assert_eq!(label("rating-star-0"), "Rate 1 star");
        assert_eq!(label("rating-star-1"), "Rate 2 stars");
        assert_eq!(
            label("rating-star-2"),
            "Clear rating, currently 3",
            "the highest filled star advertises the clear action"
        );
        assert_eq!(label("rating-star-3"), "Rate 4 stars");
        assert_eq!(label("rating-star-4"), "Rate 5 stars");
    }

    #[test]
    fn property_rows_toggle_favourite_and_seen() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (x, y) = rt.find("kv-favourite").expect("favourite row");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(!rt.state.selected_item_detail.as_ref().unwrap().favourite);

        let (x, y) = rt.find("kv-seen").expect("seen row");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(!rt.state.selected_item_detail.as_ref().unwrap().seen);
    }

    #[test]
    fn accept_all_clears_every_suggested_tag() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (x, y) = rt.find("tag-accept-all").expect("accept all button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        rt.frame(0.5);

        let tags = &rt.state.selected_item_detail.as_ref().unwrap().tags;
        assert_eq!(tags.len(), 4, "accepting keeps every tag");
        assert!(
            tags.iter().all(|tag| !tag.suggested),
            "every suggestion became confirmed"
        );
        assert!(
            rt.presented("tag-accept-all").is_none(),
            "the accept button disappears once nothing is suggested"
        );
    }

    #[test]
    fn prev_and_next_carets_step_through_the_window() {
        let mut state = state_with_item();
        state.set_window_items(vec![summary(7, "mira_maidcat_015")]);
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let (x, y) = rt.find("inspector-next").expect("next caret");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(
            rt.state.selected_item,
            Some(phoenix_core::ItemId(7)),
            "a one-item window clamps in place"
        );

        rt.state.set_window_items(vec![
            summary(7, "mira_maidcat_015"),
            summary(8, "mira_maidcat_016"),
        ]);
        rt.frame(0.0);

        let (x, y) = rt.find("inspector-next").expect("next caret");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item, Some(phoenix_core::ItemId(8)));

        let (x, y) = rt.find("inspector-prev").expect("prev caret");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item, Some(phoenix_core::ItemId(7)));
    }

    #[test]
    fn expand_button_opens_the_viewer() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(!rt.state.viewer_open);

        let (x, y) = rt.find("inspector-expand").expect("expand button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.viewer_open);
        assert_eq!(rt.state.selected_item, Some(phoenix_core::ItemId(7)));
    }

    #[test]
    fn renders_rich_identity_rows_and_grouped_tags_headless() {
        let state = DesktopState {
            selected_item: Some(phoenix_core::ItemId(7)),
            selected_item_detail: Some(sample_item()),
            inspector_extra: Some(extra_meta()),
            tag_catalog: [
                (TagId(1), "maid", "Clothing"),
                (TagId(2), "headdress", "Clothing"),
                (TagId(11), "apron", "Clothing"),
                (TagId(12), "frills", "Clothing"),
            ]
            .into_iter()
            .map(|(id, name, group)| {
                (
                    id,
                    crate::state::TagDisplayInfo {
                        name: name.to_string(),
                        group: group.to_string(),
                    },
                )
            })
            .collect(),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let labels = texts_under(&rt, "kv-table");
        for label in ["Parent folder", "Folder", "Travel", "Kyoto"] {
            assert!(labels.iter().any(|text| text == label), "missing {label}");
        }
        assert!(
            !labels
                .iter()
                .any(|text| text == "Performer" || text == "Set")
        );
        for key in [
            "kv-parent-folder",
            "kv-parent-folder-count",
            "kv-character",
            "kv-series",
            "kv-folder",
            "kv-content-rating",
            "tags-other",
            "tag-group-0",
            "tag-group-head-0",
            "tag-provenance-0",
        ] {
            assert!(rt.presented(key).is_some(), "{key} presented");
        }
    }

    #[test]
    fn hovering_quiet_suggested_tag_reveals_reject_and_uses_group_color() {
        let mut state = state_with_item();
        state.tag_catalog.insert(
            TagId(11),
            crate::state::TagDisplayInfo {
                name: "apron".to_string(),
                group: "Clothing".to_string(),
            },
        );
        state.tag_catalog.insert(
            TagId(12),
            crate::state::TagDisplayInfo {
                name: "cat ears".to_string(),
                group: "Hair & eyes".to_string(),
            },
        );

        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // Resting state: index 0 has inline actions; index 1 is a quiet chip using Hair & eyes border.
        assert!(rt.presented("tag-reject-0").is_some());
        assert!(rt.presented("tag-reject-1").is_none());
        let theme = PhoenixTheme::for_mode(true);
        let quiet_chip = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("suggested-tag-1"))
            .expect("suggested-tag-1 mounted");
        assert_eq!(quiet_chip.border_color, Some(theme.tag_hair.alpha(0.55)));

        // Hovering suggested-tag-1 reveals tag-reject-1 so the user can reject it directly.
        let (hx, hy) = rt.find("suggested-tag-1").expect("suggested-tag-1");
        rt.pointer_move(hx, hy);
        rt.frame(0.0);
        assert!(rt.presented("tag-reject-1").is_some());

        let (rx, ry) = rt.find("tag-reject-1").expect("tag-reject-1");
        rt.pointer_down(rx, ry);
        rt.pointer_up(rx, ry);
        rt.frame(0.0);
        let remaining: Vec<TagId> = rt
            .state
            .selected_item_detail
            .as_ref()
            .unwrap()
            .tags
            .iter()
            .map(|t| t.tag_id)
            .collect();
        assert!(!remaining.contains(&TagId(12)));
    }

    #[test]
    fn tag_groups_always_stack_chips_below_category_header() {
        let mut state = state_with_item();
        let detail = state.selected_item_detail.as_mut().expect("selected item");
        detail.tags = vec![
            TagAssignment {
                tag_id: TagId(101),
                suggested: false,
                provenance: provenance("user", None),
            },
            TagAssignment {
                tag_id: TagId(102),
                suggested: false,
                provenance: provenance("user", None),
            },
        ];
        state.tag_catalog.insert(
            TagId(101),
            crate::state::TagDisplayInfo {
                name: "stark".to_string(),
                group: "Character".to_string(),
            },
        );
        state.tag_catalog.insert(
            TagId(102),
            crate::state::TagDisplayInfo {
                name: "anime illustration".to_string(),
                group: "Medium".to_string(),
            },
        );

        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        for idx in 0..2 {
            let (head, _) = rt
                .presented(&format!("tag-group-head-{idx}"))
                .expect("tag group header");
            let (chips, _) = rt
                .presented(&format!("tag-chips-{idx}"))
                .expect("tag group chips");
            assert!(
                chips[1] >= head[1] + head[3] - 0.5,
                "group {idx} chips should render below header: chips={chips:?}, head={head:?}"
            );
            assert!(
                (chips[0] - head[0]).abs() < 0.5,
                "group {idx} chips should align with header left edge: chips={chips:?}, head={head:?}"
            );
            assert!(
                (chips[2] - head[2]).abs() < 0.5,
                "group {idx} chips should span full header width: chips={chips:?}, head={head:?}"
            );
        }
    }

    #[test]
    fn accept_all_button_clears_wcag_aa_in_both_themes() {
        for (mode, theme) in [
            ("dark", PhoenixTheme::for_mode(true)),
            ("light", PhoenixTheme::for_mode(false)),
        ] {
            let (ink, fill, _, hover) = accept_all_colors(&theme);
            let resting_bg = crate::theme::composite_over(fill, theme.sidebar);
            let hover_bg = crate::theme::composite_over(hover, theme.sidebar);
            let resting_ratio = crate::theme::contrast_ratio(ink, resting_bg);
            let hover_ratio = crate::theme::contrast_ratio(ink, hover_bg);
            assert!(
                resting_ratio >= 4.5,
                "{mode} Accept N resting contrast {resting_ratio:.2}:1 is below 4.5:1"
            );
            assert!(
                hover_ratio >= 4.5,
                "{mode} Accept N hover contrast {hover_ratio:.2}:1 is below 4.5:1"
            );
        }
    }

    // ── The panel always works: item, batch and folder states ──────────────────────────────

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("{key} is presented and findable"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
    }

    fn press_key(rt: &mut Runtime<DesktopState>, key: Key) {
        rt.key(KeyEvent {
            key,
            mods: Mods::default(),
        });
        rt.frame(0.0);
    }

    /// Selects all text in the focused field, then replaces it with `text` (⌘A, paste).
    fn replace_field_text(rt: &mut Runtime<DesktopState>, text: &str) {
        rt.key(KeyEvent {
            key: Key::Command('a'),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        rt.paste(text);
        rt.frame(0.0);
    }

    fn folder(id: u32, parent: Option<u32>, name: &str, items: u32) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: parent.map(FolderId),
            name: name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: id as i32,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: items,
            eagle_extra_json: None,
        }
    }

    fn element_text(rt: &Runtime<DesktopState>, key: &str) -> Option<String> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .and_then(|e| e.text)
    }

    #[test]
    fn steppers_hide_for_multi_and_folder_and_close_closes_the_pane() {
        // Multi-selection: no single-item steppers, but a close button.
        let mut rt = Runtime::new(
            multi_state(&[1, 2, 3]),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        for key in ["inspector-prev", "inspector-next", "inspector-position"] {
            assert!(
                rt.presented(key).is_none(),
                "{key} hidden for a multi-selection"
            );
        }
        assert!(rt.presented("inspector-close").is_some());

        // Folder summary: also no steppers.
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(5)),
            folders: vec![folder(5, None, "Kyoto", 12)],
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("inspector-prev").is_none());

        // Single item: steppers back; `×` closes the pane.
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("inspector-next").is_some());
        assert!(rt.state.inspector_open);
        click(&mut rt, "inspector-close");
        assert!(!rt.state.inspector_open);
    }

    #[test]
    fn multi_selection_lists_applied_tags_with_batch_removal() {
        let mut state = multi_state(&[7, 8]);
        state.selected_item = Some(phoenix_core::ItemId(7));
        state.selected_item_detail = Some(sample_item());
        state.tag_catalog.insert(
            TagId(1),
            crate::state::TagDisplayInfo {
                name: "maid".into(),
                group: "Outfit".into(),
            },
        );
        let before = state
            .selected_item_detail
            .as_ref()
            .map(|d| d.tags.iter().filter(|t| !t.suggested).count())
            .unwrap_or(0);
        assert!(before > 0, "the fixture carries confirmed tags");
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("multi-tags").is_some());
        assert!(rt.presented("multi-tag-remove-0").is_some());
        click(&mut rt, "multi-tag-remove-0");
        let after = rt
            .state
            .selected_item_detail
            .as_ref()
            .map(|d| d.tags.iter().filter(|t| !t.suggested).count())
            .unwrap_or(0);
        assert_eq!(after, before - 1, "the tag is removed from the selection");
        assert!(rt.state.undo.can_undo(), "one Undo step");
    }

    #[test]
    fn folder_notes_are_an_editable_field_that_saves() {
        let mut f = folder(5, None, "Kyoto", 12);
        f.description = Some("old notes".into());
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(5)),
            folders: vec![f],
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("folder-description-input").is_some());
        rt.state.load_folder_description_edit(FolderId(5));
        assert_eq!(rt.state.folder_description_edit.text, "old notes");
        rt.state
            .apply_folder_description(FolderId(5), "  new notes ");
        assert_eq!(
            rt.state
                .folder(FolderId(5))
                .and_then(|f| f.description.clone()),
            Some("new notes".to_string())
        );
        rt.state.apply_folder_description(FolderId(5), "   ");
        assert_eq!(
            rt.state
                .folder(FolderId(5))
                .and_then(|f| f.description.clone()),
            None
        );
    }

    #[test]
    fn section_headers_share_the_quiet_micro_style() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let theme = PhoenixTheme::for_mode(true);
        let head = texts_under(&rt, "details-head");
        assert_eq!(head, vec!["PROPERTIES".to_string()]);
        let ink = rt
            .elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some("PROPERTIES"))
            .and_then(|e| e.text_color)
            .expect("header ink");
        assert_eq!(ink, theme.text_tertiary);
    }

    #[test]
    fn prompt_action_only_appears_when_embedded_metadata_is_present() {
        let mut state = state_with_item();
        assert!(
            inspector_plugin_actions(&state).is_empty(),
            "zero bundled plugins means no Inspector actions until installed"
        );
        let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut state,
            &[crate::prompt_tags::PLUGIN_ID],
        );
        let expected = inspector_plugin_actions(&state);
        assert!(
            !expected.is_empty(),
            "an installed and enabled prompt extractor contributes an Inspector action"
        );
        let mut rt = Runtime::new(state, view, (420.0, 2400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("inspector-plugins").is_none());
        let theme = PhoenixTheme::for_mode(true);
        assert!(plugin_panel_section(&rt.state, &theme, true).is_some());
        assert!(plugin_panel_section(&rt.state, &theme, false).is_none());
    }

    #[test]
    fn inspector_scroll_has_a_scrollbar_gutter() {
        let mut rt = Runtime::new(state_with_item(), view, (420.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("inspector-scroll"))
            .expect("scroll body");
        assert!(info.scroll_axes[1], "the body scrolls vertically");
        assert!(
            (info.inset[2] - SCROLL_GUTTER).abs() < 0.5,
            "right gutter: {:?}",
            info.inset
        );
    }

    #[test]
    fn prev_and_next_carets_sync_the_selected_detail() {
        let mut state = state_with_item();
        state.set_window_items(vec![
            summary(7, "mira_maidcat_015"),
            summary(8, "mira_maidcat_016"),
        ]);
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            rt.state.selected_item_detail.as_ref().map(|item| item.id),
            Some(phoenix_core::ItemId(7))
        );

        click(&mut rt, "inspector-next");
        assert_eq!(rt.state.selected_item, Some(phoenix_core::ItemId(8)));
        assert_eq!(
            rt.state.selected_item_detail.as_ref().map(|item| item.id),
            Some(phoenix_core::ItemId(8)),
            "stepping forward loads the next item's detail"
        );
        assert!(
            rt.presented("stage").is_some(),
            "the item panel keeps working"
        );

        click(&mut rt, "inspector-prev");
        assert_eq!(rt.state.selected_item, Some(phoenix_core::ItemId(7)));
        assert_eq!(
            rt.state.selected_item_detail.as_ref().map(|item| item.id),
            Some(phoenix_core::ItemId(7))
        );
    }

    #[test]
    fn clicking_the_name_opens_an_inline_editor_that_renames_on_enter() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("inspector-name-edit").is_none());

        click(&mut rt, "meta-name-button");
        assert!(rt.state.inspector_editing_name);
        assert!(rt.presented("inspector-name-edit").is_some());

        replace_field_text(&mut rt, "renamed_artwork");
        press_key(&mut rt, Key::Enter);

        assert!(!rt.state.inspector_editing_name, "Enter leaves the field");
        let item = rt.state.selected_item_detail.as_ref().unwrap();
        assert_eq!(item.name, "renamed_artwork");
        assert_eq!(
            rt.state
                .store
                .resident()
                .next()
                .map(|item| item.name.clone()),
            None,
            "the window list has no row for this fixture"
        );
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Renamed to renamed_artwork")
        );
    }

    #[test]
    fn escape_leaves_the_rename_field_without_saving() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        click(&mut rt, "meta-name-button");
        replace_field_text(&mut rt, "discarded");
        press_key(&mut rt, Key::Escape);

        assert!(!rt.state.inspector_editing_name);
        assert_eq!(
            rt.state.selected_item_detail.as_ref().unwrap().name,
            "mira_maidcat_015"
        );
    }

    #[test]
    fn clicking_away_from_the_rename_field_saves_the_typed_name() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        click(&mut rt, "meta-name-button");
        replace_field_text(&mut rt, "saved_by_blur");
        click(&mut rt, "inspector-copy");

        assert!(!rt.state.inspector_editing_name);
        assert_eq!(
            rt.state.selected_item_detail.as_ref().unwrap().name,
            "saved_by_blur"
        );
    }

    #[test]
    fn source_url_field_saves_the_typed_url() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        click(&mut rt, "inspector-url-input");
        rt.paste("https://example.com/source");
        rt.frame(0.0);
        press_key(&mut rt, Key::Enter);

        assert_eq!(
            rt.state
                .selected_item_detail
                .as_ref()
                .unwrap()
                .url
                .as_deref(),
            Some("https://example.com/source")
        );
        assert!(
            rt.presented("inspector-url-open").is_some(),
            "the open-source button appears once a URL is saved"
        );
    }

    #[test]
    fn rating_stars_persist_into_the_window_list() {
        let mut state = state_with_item();
        state.set_window_items(vec![summary(7, "mira_maidcat_015")]);
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(rt.state.store.get(0).unwrap().rating, 0);

        click(&mut rt, "rating-star-4");
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 5);
        assert_eq!(
            rt.state.store.get(0).unwrap().rating,
            5,
            "the row follows the detail"
        );
    }

    #[test]
    fn add_tag_field_adds_a_confirmed_tag_and_clears() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("inspector-add-tag").is_some());
        assert!(rt.presented("inspector-tag-input").is_some());

        click(&mut rt, "inspector-tag-input");
        rt.paste("portrait");
        rt.frame(0.0);
        press_key(&mut rt, Key::Enter);

        let item = rt.state.selected_item_detail.as_ref().unwrap();
        let added = item
            .tags
            .iter()
            .find(|tag| {
                rt.state
                    .tag_catalog
                    .get(&tag.tag_id)
                    .is_some_and(|info| info.name == "portrait")
            })
            .expect("the new tag is attached to the item");
        assert!(!added.suggested, "a typed tag is confirmed, not suggested");
        assert!(rt.state.inspector_tag_input.is_empty(), "the field clears");
        assert!(rt.state.inspector_tag_edit.text.is_empty());
    }

    #[test]
    fn clicking_a_confirmed_tag_filters_the_library_by_that_tag() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let view_before = rt.state.active_view;
        let folder_before = rt.state.active_folder;
        click(&mut rt, "tag-0");
        assert_eq!(rt.state.filter.tags, vec![TagPredicate::Has(TagId(1))]);
        // The folder scope and view stay put (no sidebar / history desync).
        assert_eq!(rt.state.active_view, view_before);
        assert_eq!(rt.state.active_folder, folder_before);
    }

    #[test]
    fn clicking_a_tag_appends_to_other_tag_filters_and_toggles_off() {
        let mut state = state_with_item();
        state.active_view = ActiveView::SetDetail;
        state.active_folder = Some(FolderId(7));
        state.filter.tags = vec![TagPredicate::Has(TagId(99))];
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        click(&mut rt, "tag-0");
        assert_eq!(
            rt.state.filter.tags,
            vec![TagPredicate::Has(TagId(99)), TagPredicate::Has(TagId(1))],
            "the existing tag filter is kept"
        );
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert_eq!(rt.state.active_folder, Some(FolderId(7)));
        assert!(rt.state.nav_back.is_empty(), "no history entry is pushed");

        click(&mut rt, "tag-0");
        assert_eq!(rt.state.filter.tags, vec![TagPredicate::Has(TagId(99))]);
    }

    #[test]
    fn removing_a_confirmed_tag_drops_it_from_the_item() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("tag-remove-1").is_some());

        click(&mut rt, "tag-remove-1");
        let remaining: Vec<TagId> = rt
            .state
            .selected_item_detail
            .as_ref()
            .unwrap()
            .tags
            .iter()
            .map(|tag| tag.tag_id)
            .collect();
        assert!(!remaining.contains(&TagId(2)));
        assert!(remaining.contains(&TagId(1)), "the other tag stays");
    }

    #[test]
    fn notes_field_saves_the_annotation_on_enter() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("inspector-note-input").is_some());

        click(&mut rt, "inspector-note-input");
        rt.paste("best frame of the set");
        rt.frame(0.0);
        press_key(&mut rt, Key::Enter);

        assert_eq!(
            rt.state
                .selected_item_detail
                .as_ref()
                .unwrap()
                .annotation
                .as_deref(),
            Some("best frame of the set")
        );
    }

    #[test]
    fn source_url_opens_through_the_system_handler() {
        let mut state = state_with_item();
        state.selected_item_detail.as_mut().unwrap().url = Some("https://example.com/art".into());
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("inspector-url-input").is_some());

        click(&mut rt, "inspector-url-open");
        assert_eq!(
            rt.take_url_requests(),
            vec!["https://example.com/art".to_string()]
        );
    }

    #[test]
    fn batch_inspector_rates_favourites_and_sees_every_selected_item() {
        let state = multi_state(&[7, 8]);
        let mut rt = Runtime::new(state, view, (420.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        for key in [
            "multi-summary",
            "multi-items",
            "multi-size",
            "multi-rating",
            "multi-add-tag",
            "multi-tag-input",
            "multi-fav-all",
            "multi-unfav-all",
            "multi-seen-all",
            "multi-compare",
            "multi-trash",
        ] {
            assert!(rt.presented(key).is_some(), "{key} presented");
        }

        click(&mut rt, "multi-rating-star-2");
        assert!(rt.state.store.resident().all(|item| item.rating == 3));
        assert_eq!(rt.state.status_toast.as_deref(), Some("Rated 2 items 3★"));

        // Clicking the highest filled star clears every selected item.
        click(&mut rt, "multi-rating-star-2");
        assert!(rt.state.store.resident().all(|item| item.rating == 0));

        click(&mut rt, "multi-fav-all");
        assert!(rt.state.store.resident().all(|item| item.favourite));

        click(&mut rt, "multi-unfav-all");
        assert!(rt.state.store.resident().all(|item| !item.favourite));

        click(&mut rt, "multi-seen-all");
        assert!(rt.state.store.resident().all(|item| item.seen));
    }

    #[test]
    fn batch_only_touches_the_selected_items() {
        let mut state = multi_state(&[7, 8]);
        state.push_window_item(summary(9, "mira_maidcat_017"));
        let mut rt = Runtime::new(state, view, (420.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        click(&mut rt, "multi-rating-star-3");
        click(&mut rt, "multi-fav-all");
        let by_id = |rt: &Runtime<DesktopState>, id: u32| {
            rt.state
                .store
                .resident()
                .find(|item| item.id == phoenix_core::ItemId(id))
                .map(|item| (item.rating, item.favourite))
                .expect("item in window")
        };
        assert_eq!(by_id(&rt, 7), (4, true));
        assert_eq!(by_id(&rt, 8), (4, true));
        assert_eq!(by_id(&rt, 9), (0, false), "unselected items are untouched");
    }

    #[test]
    fn batch_inspector_shows_the_count_and_the_combined_size() {
        let state = multi_state(&[7, 8, 9]);
        let mut rt = Runtime::new(state, view, (420.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let title = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("multi-title"))
            .expect("title");
        assert_eq!(title.text.as_deref(), Some("3 items selected"));
        let row = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("multi-size"))
            .expect("size row");
        let value = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.text.as_deref() == Some("3.0 MB") && e.path.starts_with(&format!("{}/", row.path))
            })
            .expect("three 1 MiB items sum to 3.0 MB");
        assert!(value.rect[2] > 0.0);
    }

    #[test]
    fn batch_tag_field_tags_every_selected_item_and_clears() {
        let mut state = multi_state(&[7, 8]);
        let mut detail = sample_item();
        detail.id = phoenix_core::ItemId(7);
        detail.tags.clear();
        state.selected_item = Some(phoenix_core::ItemId(7));
        state.selected_item_detail = Some(detail);
        let mut rt = Runtime::new(state, view, (420.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        click(&mut rt, "multi-tag-input");
        rt.paste("holiday");
        rt.frame(0.0);
        press_key(&mut rt, Key::Enter);

        assert!(
            rt.state
                .tag_catalog
                .values()
                .any(|info| info.name == "holiday"),
            "the tag exists in the catalog"
        );
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Added tag “holiday” to 2 items")
        );
        assert!(rt.state.inspector_tag_input.is_empty(), "the field clears");
        assert!(rt.state.inspector_tag_edit.text.is_empty());
    }

    #[test]
    fn batch_tag_placeholder_names_the_selection_size() {
        let state = multi_state(&[7, 8, 9, 10]);
        let mut rt = Runtime::new(state, view, (420.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let input = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("multi-tag-input"))
            .expect("batch tag input");
        assert_eq!(
            input.label.as_deref(),
            Some("Add tag to all 4 selected items")
        );
    }

    #[test]
    fn batch_compare_opens_the_viewer_side_by_side() {
        let state = multi_state(&[7, 8]);
        let mut rt = Runtime::new(state, view, (420.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);

        click(&mut rt, "multi-compare");
        assert!(rt.state.viewer_open, "the viewer opens for the comparison");
        assert_eq!(rt.state.selected_item, Some(phoenix_core::ItemId(7)));
        assert_eq!(rt.state.viewer_compare_item, Some(phoenix_core::ItemId(8)));
    }

    #[test]
    fn batch_trash_removes_every_selected_item() {
        let mut state = multi_state(&[7, 8]);
        state.push_window_item(summary(9, "mira_maidcat_017"));
        let mut rt = Runtime::new(state, view, (420.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);

        click(&mut rt, "multi-trash");
        assert_eq!(rt.state.store.len(), 1);
        assert_eq!(rt.state.store.get(0).unwrap().id, phoenix_core::ItemId(9));
        assert!(rt.state.multi_selection.is_empty());
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Moved 2 items to Suzaku Trash (source files untouched)")
        );
    }

    #[test]
    fn folder_inspector_renders_while_browsing_sets() {
        let mut folder_meta = HashMap::new();
        folder_meta.insert(
            FolderId(1),
            crate::state::FolderDisplayMeta {
                recursive_item_count: 5_214,
                child_count: 1,
                ..crate::state::FolderDisplayMeta::default()
            },
        );
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(1)),
            folders: vec![
                folder(1, None, "Holiday", 66),
                folder(2, Some(1), "Day one", 66),
            ],
            folder_meta,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(
            rt.presented("folder-panel").is_some(),
            "browsing folders never shows a dead empty box"
        );
        assert!(rt.presented("inspector-empty").is_none());
        for key in [
            "folder-name",
            "folder-cover",
            "kv-folder-sets",
            "kv-folder-items",
            "folder-pin",
            "folder-open-all",
            "inspector-actions",
        ] {
            assert!(rt.presented(key).is_some(), "{key} presented");
        }

        let value_of = |rt: &Runtime<DesktopState>, key: &str| {
            let row = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} row"));
            rt.elements()
                .into_iter()
                .filter(|e| e.path.starts_with(&format!("{}/", row.path)))
                .find_map(|e| {
                    e.text
                        .filter(|text| text != "Subfolders" && text != "Items")
                })
                .unwrap_or_else(|| panic!("{key} has a value"))
        };
        assert_eq!(
            value_of(&rt, "kv-folder-items"),
            "5,214",
            "recursive item count"
        );
        assert_eq!(value_of(&rt, "kv-folder-sets"), "1", "child folder count");

        click(&mut rt, "folder-open-all");
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));
    }

    #[test]
    fn folder_inspector_pins_and_unpins_the_folder() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(1)),
            folders: vec![folder(1, None, "Holiday", 4)],
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("folder-pin"))
                .and_then(|e| e.label),
            Some("Pin folder".to_string())
        );

        click(&mut rt, "folder-pin");
        assert!(rt.state.folders[0].pinned);
        assert_eq!(rt.state.status_toast.as_deref(), Some("Pinned “Holiday”"));
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("folder-pin"))
                .and_then(|e| e.label),
            Some("Unpin folder".to_string())
        );

        click(&mut rt, "folder-pin");
        assert!(!rt.state.folders[0].pinned);
    }

    #[test]
    fn folder_inspector_names_the_parent_folder() {
        let state = DesktopState {
            active_view: ActiveView::SetsGrid,
            active_folder: Some(FolderId(2)),
            folders: vec![
                folder(1, None, "Holiday", 66),
                folder(2, Some(1), "Day one", 66),
            ],
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let row = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("kv-folder-parent"))
            .expect("parent row mounted");
        let label = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.text.as_deref() == Some("Holiday")
                    && e.path.starts_with(&format!("{}/", row.path))
            })
            .expect("the parent folder is named in the row");
        assert!(label.rect[2] > 0.0);
    }

    fn document_item() -> Item {
        Item {
            id: phoenix_core::ItemId(21),
            name: "contract".to_string(),
            ext: "pdf".to_string(),
            kind: MediaKind::Other,
            width: 0,
            height: 0,
            size_bytes: 2 * 1024 * 1024,
            duration_ms: None,
            rating: 0,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            tags: Vec::new(),
            palettes: Vec::new(),
            ..sample_item()
        }
    }

    fn texts_under(rt: &Runtime<DesktopState>, key: &str) -> Vec<String> {
        let root = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} presented"));
        rt.elements()
            .into_iter()
            .filter(|e| e.path.starts_with(&format!("{}/", root.path)))
            .filter_map(|e| e.text)
            .collect()
    }

    #[test]
    fn plain_documents_show_generic_properties_and_no_cosplay_rows() {
        let state = DesktopState {
            selected_item: Some(phoenix_core::ItemId(21)),
            selected_item_detail: Some(document_item()),
            inspector_extra: Some(InspectorExtraMeta::default()),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        for key in [
            "kv-size",
            "meta-line",
            "kv-favourite",
            "kv-seen",
            "kv-folders",
            "stage-monogram",
        ] {
            assert!(rt.presented(key).is_some(), "{key} presented");
        }
        for key in [
            "kv-dimensions",
            "kv-duration",
            "kv-parent-folder",
            "kv-character",
            "kv-series",
            "kv-folder",
            "palette-strip",
        ] {
            assert!(
                rt.presented(key).is_none(),
                "{key} must not render for a PDF"
            );
        }
        let table = texts_under(&rt, "kv-table");
        for banned in ["Performer", "Character", "Series", "Set"] {
            assert!(
                !table.iter().any(|text| text == banned),
                "an ordinary document must not show an empty {banned:?} label"
            );
        }
        assert!(
            table.contains(&"2.0 MB".to_string()),
            "file size shown: {table:?}"
        );
        assert_eq!(
            element_text(&rt, "meta-line").as_deref(),
            Some("PDF · File"),
            "format shown once, under the name"
        );
        for dup in ["kv-format", "kv-rating"] {
            assert!(
                rt.presented(dup).is_none(),
                "{dup} is not repeated in PROPERTIES"
            );
        }
        assert!(
            texts_under(&rt, "stage-monogram").contains(&"PDF".to_string()),
            "the format glyph names the extension"
        );
    }

    #[test]
    fn videos_show_dimensions_duration_and_format() {
        let mut video = document_item();
        video.ext = "mp4".to_string();
        video.kind = MediaKind::Video;
        video.width = 1920;
        video.height = 1080;
        video.duration_ms = Some(150_000);
        let state = DesktopState {
            selected_item: Some(video.id),
            selected_item_detail: Some(video),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let table = texts_under(&rt, "kv-table");
        assert!(table.contains(&"1920 × 1080".to_string()), "{table:?}");
        assert!(table.contains(&"2:30".to_string()), "{table:?}");
        assert_eq!(
            element_text(&rt, "meta-line").as_deref(),
            Some("MP4 · Video")
        );
        assert!(
            !table.contains(&"MP4 · Video".to_string()),
            "not duplicated: {table:?}"
        );
        assert!(
            rt.presented("histogram-bar-0").is_none(),
            "the luminance histogram is for images only"
        );
    }

    #[test]
    fn identity_rows_appear_only_when_the_library_carries_them() {
        let mut state = state_with_item();
        state.inspector_extra = Some(InspectorExtraMeta {
            parent_folder: Some(("Travel".to_string(), 12)),
            ..InspectorExtraMeta::default()
        });
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("kv-parent-folder").is_some());
        assert!(rt.presented("kv-character").is_none());
        assert!(rt.presented("kv-series").is_none());
    }

    #[test]
    fn folder_pills_name_the_folders_and_jump_to_them() {
        let mut state = state_with_item();
        state.folders = vec![
            folder(1, None, "Holiday", 10),
            folder(2, Some(1), "Day one", 5),
        ];
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let pills = texts_under(&rt, "kv-folders");
        assert!(pills.contains(&"Holiday".to_string()), "{pills:?}");
        assert!(
            pills.contains(&"Holiday / Day one".to_string()),
            "{pills:?}"
        );

        click(&mut rt, "folder-pill-2");
        assert_eq!(rt.state.active_folder, Some(FolderId(2)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
    }

    #[test]
    fn unfiled_items_say_so() {
        let state = DesktopState {
            selected_item: Some(phoenix_core::ItemId(21)),
            selected_item_detail: Some(document_item()),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("kv-folders-none").is_some());
    }

    /// The focused field's caret line sits on the field's own vertical centre line: the
    /// placeholder and typed text are centred, not hugging the top edge.
    fn assert_caret_centred(rt: &Runtime<DesktopState>, key: &str) {
        let element = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} presented"));
        let caret = element
            .caret
            .unwrap_or_else(|| panic!("{key} is focused, so it has a caret"));
        let field_mid = element.rect[1] + element.rect[3] / 2.0;
        let caret_mid = caret[1] + caret[3] / 2.0;
        assert!(
            (field_mid - caret_mid).abs() <= 1.0,
            "{key} draws its text {:.2}pt off the field's centre line",
            caret_mid - field_mid
        );
    }

    #[test]
    fn every_single_line_textbox_is_vertically_centred() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1400.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        for key in [
            "inspector-note-input",
            "inspector-url-input",
            "inspector-tag-input",
        ] {
            click(&mut rt, key);
            assert_caret_centred(&rt, key);
        }

        click(&mut rt, "meta-name-button");
        rt.frame(0.0);
        assert_caret_centred(&rt, "inspector-name-edit");

        let mut rt = Runtime::new(
            multi_state(&[7, 8]),
            view,
            (420.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        click(&mut rt, "multi-tag-input");
        assert_caret_centred(&rt, "multi-tag-input");
    }

    #[test]
    fn textbox_placeholders_use_the_final_copy() {
        let rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1400.0),
            Env::new(true, 1.0),
        );
        let mut rt = rt;
        rt.frame(0.0);
        let label_of = |rt: &Runtime<DesktopState>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.label)
        };
        assert_eq!(
            label_of(&rt, "inspector-note-input").as_deref(),
            Some("Note")
        );
        assert_eq!(
            label_of(&rt, "inspector-url-input").as_deref(),
            Some("Source URL")
        );
        assert_eq!(
            label_of(&rt, "inspector-tag-input").as_deref(),
            Some("Add tag")
        );
    }

    #[test]
    fn expand_button_still_opens_the_viewer_for_non_images() {
        let state = DesktopState {
            selected_item: Some(phoenix_core::ItemId(21)),
            selected_item_detail: Some(document_item()),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "inspector-expand");
        assert!(rt.state.viewer_open);
    }

    /// A real PNG on disk drives both the native histogram and the embedded metadata section.
    #[test]
    fn histogram_and_embedded_metadata_render_for_a_real_png() {
        let dir = std::env::temp_dir().join(format!("phoenix-inspector-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("histogram-sample.png");
        let image = image::RgbImage::from_fn(16, 16, |x, y| {
            image::Rgb([(x * 16) as u8, (y * 16) as u8, 96])
        });
        image.save(&path).expect("write the fixture PNG");

        let mut state = state_with_item();
        state
            .item_media_paths
            .insert(phoenix_core::ItemId(7), (path.clone(), 0));
        let mut rt = Runtime::new(state, view, (420.0, 1400.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt.presented("histogram").is_some(), "histogram section");
        assert!(rt.presented("histogram-ch-C").is_some());
        let (bars, _) = rt.presented("histogram-bars").expect("histogram bars");
        assert!(
            (bars[3] - HISTOGRAM_HEIGHT).abs() < 0.5,
            "the histogram is {HISTOGRAM_HEIGHT} pt tall: {}",
            bars[3]
        );

        assert!(rt.presented("metadata-section").is_some());
        assert!(rt.presented("metadata-0").is_some());

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn preview_card_falls_back_to_extra_thumb_path_when_media_paths_empty() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-inspector-thumb-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thumb-fallback.png");
        let image = image::RgbImage::from_fn(24, 24, |x, y| {
            image::Rgb([(x * 10) as u8, (y * 10) as u8, 180])
        });
        image.save(&path).expect("write fallback thumb PNG");

        let mut state = state_with_item();
        assert!(state.item_media_paths.is_empty());
        state.inspector_extra = Some(InspectorExtraMeta {
            thumb_path: Some(path.clone()),
            ..InspectorExtraMeta::default()
        });
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(
            rt.presented("stage-image").is_some(),
            "preview_card should render stage-image from extra.thumb_path when item_media_paths is empty"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn action_bar_copies_the_real_path_and_requests_reveal_and_open() {
        let mut state = state_with_item();
        let path = std::path::PathBuf::from("/tmp/mira_maidcat_015.jpg");
        state
            .item_media_paths
            .insert(phoenix_core::ItemId(7), (path.clone(), 0));
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        click(&mut rt, "inspector-copy");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Copied /tmp/mira_maidcat_015.jpg")
        );

        click(&mut rt, "inspector-folder");
        let requests = rt.take_path_requests();
        assert_eq!(requests.len(), 1, "one reveal request");
        assert_eq!(requests[0].path, path);
        assert_eq!(requests[0].action, rune::PathAction::Reveal);

        click(&mut rt, "inspector-export");
        let requests = rt.take_path_requests();
        assert_eq!(requests.len(), 1, "one open request");
        assert_eq!(requests[0].path, path);
        assert_eq!(requests[0].action, rune::PathAction::Open);
    }

    #[test]
    fn action_bar_trashes_the_item_and_opens_the_viewer() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        click(&mut rt, "inspector-similar");
        assert!(rt.state.viewer_open, "Expand to Viewer opens the viewer");

        click(&mut rt, "inspector-delete");
        assert!(rt.state.store.is_empty());
        assert_eq!(rt.state.selected_item, None);
    }

    #[test]
    fn select_all_over_a_huge_snapshot_renders_cheaply_and_labels_partial_figures() {
        let mut state = DesktopState::default();
        state.store.install_snapshot(
            std::sync::Arc::new(crate::item_store::QuerySnapshot::new(
                (1..=200_000).collect(),
                Vec::new(),
            )),
            true,
            0,
        );
        state.store.insert_chunk(
            0,
            crate::item_store::Hydrated {
                items: (1..=256).map(|id| Some(summary(id, "x"))).collect(),
                media_paths: HashMap::new(),
            },
        );
        state.select_all_items();
        assert_eq!(state.multi_selection.len(), 200_000);
        let started = std::time::Instant::now();
        let mut rt = Runtime::new(state, view, (420.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a 200k selection must not be walked per frame: {:?}",
            started.elapsed()
        );
        let title = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("multi-title"))
            .expect("batch title");
        assert_eq!(title.text.as_deref(), Some("200000 items selected"));
        let partial = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.text)
            .any(|text| text.contains("of 256 loaded"));
        assert!(partial, "figures that only see loaded rows say so");
    }

    #[test]
    fn colour_dots_copy_their_hex_and_the_action_bar_offers_export() {
        let mut rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let swatches = rt
            .state
            .selected_item_detail
            .as_ref()
            .map(|item| item.palettes.clone())
            .expect("the sample item has a palette");
        assert!(!swatches.is_empty());
        assert_eq!(
            swatch_hex(&ColorSwatch {
                r: 0xD9,
                g: 0x0A,
                b: 0x04,
                ratio: 0.3,
                oklab_bin: 1
            }),
            "#D90A04"
        );
        // Single unified proportional palette bar — NO duplicate row of circular dots below it!
        assert!(
            rt.presented("palette-dots").is_none(),
            "duplicate palette-dots row must not be rendered"
        );
        for index in 0..swatches.len() {
            let key = format!("palette-swatch-{index}");
            assert!(
                rt.presented(&key).is_some(),
                "{key} is presented in the unified palette bar"
            );
        }
        assert!(
            rt.presented("inspector-export-selection").is_some(),
            "Export… sits in the action bar"
        );
        // Right-clicking a palette segment copies its hex to the clipboard with a toast.
        let (x, y) = rt.find("palette-swatch-0").expect("swatch");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let expected = format!("Copied {}", swatch_hex(&swatches[0]));
        assert_eq!(rt.state.status_toast.as_deref(), Some(expected.as_str()));

        // In the Trash the single-item bar swaps "Move to Trash" for Restore.
        rt.state.trash_view = true;
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0);
        let mounted = |key: &str| {
            rt.elements()
                .into_iter()
                .any(|e| e.key.as_deref() == Some(key) && !e.exiting)
        };
        assert!(mounted("inspector-restore"));
        assert!(!mounted("inspector-delete"));
    }

    #[test]
    fn multi_selection_tags_come_from_the_library_and_follow_undo() {
        let (lib, dir) = crate::library::tests::seeded_library("multi-tags");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            folders: boot.folders,
            tag_catalog: boot.tag_catalog,
            ..DesktopState::default()
        };
        let ids = [phoenix_core::ItemId(1), phoenix_core::ItemId(2)];
        s.multi_selection = ids.into_iter().collect();
        let kyoto = s.apply_items_add_tag(&ids, "kyoto").expect("tag");
        s.apply_items_add_tag(&[phoenix_core::ItemId(1)], "night");
        let tags = multi_selection_tags(&s);
        assert_eq!(
            tags.first(),
            Some(&(kyoto, 2)),
            "most common first: {tags:?}"
        );
        assert_eq!(tags.len(), 2);

        assert!(s.apply_items_remove_tag(&ids, kyoto));
        assert!(!multi_selection_tags(&s).iter().any(|(t, _)| *t == kyoto));
        s.undo_last_edit();
        assert!(
            multi_selection_tags(&s)
                .iter()
                .any(|(t, c)| *t == kyoto && *c == 2),
            "undo shows the tag again without a manual refresh"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn multi_selection_tags_are_counted_off_the_ui_thread_with_a_waker() {
        let (lib, dir) = crate::library::tests::seeded_library("multi-tags-worker");
        let boot = lib.bootstrap().expect("bootstrap");
        let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&wakes);
        let mut s = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            folders: boot.folders,
            tag_catalog: boot.tag_catalog,
            ..DesktopState::default()
        };
        let ids = [phoenix_core::ItemId(1), phoenix_core::ItemId(2)];
        let kyoto = s.apply_items_add_tag(&ids, "kyoto").expect("tag");
        // Wire the waker after seeding the tag so `apply_items_add_tag`'s recursive tag count
        // refresh runs inline and does not add an unrelated wake to the multi-selection count.
        s.waker = Some(std::sync::Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        invalidate_multi_tags();
        s.multi_selection = ids.into_iter().collect();

        // The first frame only asks the worker; asking again does not queue a second job.
        assert!(multi_selection_tags(&s).is_empty());
        let _ = multi_selection_tags(&s);
        let wait_for_wake = |count: usize| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while wakes.load(std::sync::atomic::Ordering::SeqCst) < count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker never woke the UI"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        wait_for_wake(1);
        assert_eq!(multi_selection_tags(&s), vec![(kyoto, 2)]);
        assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A new selection keeps the previous tags on screen until its own answer lands.
        s.multi_selection = [phoenix_core::ItemId(1)].into_iter().collect();
        assert_eq!(multi_selection_tags(&s), vec![(kyoto, 2)]);
        wait_for_wake(2);
        assert_eq!(multi_selection_tags(&s), vec![(kyoto, 1)]);

        // An answer computed before an edit is dropped, and the edited state is asked for.
        s.multi_selection = ids.into_iter().collect();
        let _ = multi_selection_tags(&s);
        wait_for_wake(3);
        invalidate_multi_tags();
        assert!(
            multi_selection_tags(&s).is_empty(),
            "stale answer is not used"
        );
        wait_for_wake(4);
        assert_eq!(multi_selection_tags(&s), vec![(kyoto, 2)]);
        invalidate_multi_tags();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn huge_selections_skip_the_tag_listing() {
        let s = DesktopState {
            multi_selection: (0..(MULTI_TAG_SCAN_LIMIT as u32 + 1))
                .map(phoenix_core::ItemId)
                .collect(),
            ..DesktopState::default()
        };
        assert!(multi_selection_tags(&s).is_empty());
    }

    // ── inline video preview & read-only guards ──────────────────────────────────────────

    fn video_item_state() -> DesktopState {
        let mut item = sample_item();
        item.kind = MediaKind::Video;
        item.ext = "mp4".to_string();
        item.duration_ms = Some(42_000);
        DesktopState {
            selected_item: Some(item.id),
            selected_item_detail: Some(item),
            inspector_open: true,
            ..DesktopState::default()
        }
    }

    #[test]
    fn video_preview_shows_playback_controls_and_photos_do_not() {
        stop_inspector_video_player();
        let mut rt = Runtime::new(
            video_item_state(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        for key in [
            "inspector-video-bar",
            "inspector-video-play",
            "inspector-video-mute",
            "inspector-video-external",
            "inspector-expand",
        ] {
            assert!(
                rt.presented(key).is_some(),
                "{key} is presented for a video"
            );
        }
        let ([sx, sy, sw, sh], _) = rt.presented("stage").expect("preview frame");
        let ([bx, by, bw, bh], _) = rt.presented("inspector-video-bar").expect("bar");
        assert!(
            bx >= sx && by >= sy && bx + bw <= sx + sw + 0.5 && by + bh <= sy + sh + 0.5,
            "the bar sits inside the preview"
        );
        let label = |rt: &Runtime<DesktopState>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.label)
        };
        assert_eq!(
            label(&rt, "inspector-video-external").as_deref(),
            Some("Open in Default Player")
        );

        // Global Mute shows as muted; unmuting the preview lifts it.
        rt.state.prefs.video_global_mute = true;
        INSPECTOR_MUTED.with(|c| c.set(false));
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(
            label(&rt, "inspector-video-mute").as_deref(),
            Some("Unmute preview")
        );
        click(&mut rt, "inspector-video-mute");
        assert!(!rt.state.prefs.video_global_mute);
        assert!(!inspector_video_muted(&rt.state));
        assert_eq!(
            label(&rt, "inspector-video-mute").as_deref(),
            Some("Mute preview")
        );
        click(&mut rt, "inspector-video-mute");
        assert!(inspector_video_muted(&rt.state));

        // Without a live player the play button opens the clip in the viewer.
        click(&mut rt, "inspector-video-play");
        assert!(rt.state.viewer_open);

        let rt = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        for key in [
            "inspector-video-bar",
            "inspector-video-play",
            "inspector-video-mute",
        ] {
            assert!(rt.presented(key).is_none(), "{key} is hidden for a photo");
        }
    }

    #[test]
    fn video_preview_player_stops_whenever_a_viewer_opens() {
        let path =
            std::env::temp_dir().join(format!("suzaku-inspector-{}.mp4", std::process::id()));
        std::fs::write(&path, b"not really a video").expect("temp file");
        stop_inspector_video_player();
        let mut state = video_item_state();
        state.waker = Some(std::sync::Arc::new(|| {}));
        state.inspector_extra = Some(InspectorExtraMeta {
            original_path: Some(path.clone()),
            ..InspectorExtraMeta::default()
        });
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(
            inspector_video_active(),
            "a live session attaches the inline player"
        );
        assert!(inspector_video_muted(&rt.state), "the preview starts muted");
        // The poll reports a player change once (so the poster gives way), then stays quiet.
        assert!(tick_inspector_video(&rt.state), "first sighting repaints");
        assert!(!tick_inspector_video(&rt.state), "no change, no repaint");

        // Opening any viewer stops it at once (poll tick) and keeps it stopped (view).
        rt.state.viewer_pane_open = true;
        tick_inspector_video(&rt.state);
        assert!(!inspector_video_active());
        rt.invalidate();
        rt.frame(0.0);
        assert!(!inspector_video_active());

        // Back to the inspector alone: it plays again; closing the inspector stops it.
        rt.state.viewer_pane_open = false;
        rt.invalidate();
        rt.frame(0.0);
        assert!(inspector_video_active());
        rt.state.inspector_open = false;
        tick_inspector_video(&rt.state);
        assert!(!inspector_video_active());

        // A photo selection never attaches it.
        rt.state.inspector_open = true;
        rt.state.selected_item_detail.as_mut().unwrap().kind = MediaKind::Image;
        rt.invalidate();
        rt.frame(0.0);
        assert!(!inspector_video_active());
        stop_inspector_video_player();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn read_only_mode_blocks_inspector_edits() {
        let mut state = state_with_item();
        state.prefs.read_only_mode = true;
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let before = rt.state.selected_item_detail.clone().unwrap();

        click(&mut rt, "rating-star-4");
        assert_eq!(
            rt.state.selected_item_detail.as_ref().unwrap().rating,
            before.rating
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.starts_with("Read-only mode is on")),
            "a toast explains the refusal: {:?}",
            rt.state.status_toast
        );

        let id = before.id;
        toggle_favourite(&mut rt.state, id);
        toggle_seen(&mut rt.state, id);
        accept_all_suggested(&mut rt.state);
        let after = rt.state.selected_item_detail.clone().unwrap();
        assert_eq!(after.favourite, before.favourite);
        assert_eq!(after.seen, before.seen);
        assert_eq!(
            after.tags.iter().filter(|t| t.suggested).count(),
            before.tags.iter().filter(|t| t.suggested).count(),
            "suggested tags stay unconfirmed"
        );
        let first_tag = before.tags[0].tag_id;
        reject_tag(&mut rt.state, first_tag);
        assert_eq!(
            rt.state.selected_item_detail.as_ref().unwrap().tags.len(),
            before.tags.len()
        );

        // Read-only off: the same click writes.
        rt.state.prefs.read_only_mode = false;
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "rating-star-4");
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 5);
    }

    #[test]
    fn camera_exif_section_renders_when_camera_metadata_is_present() {
        let mut state = state_with_item();
        state.inspector_extra = Some(InspectorExtraMeta {
            camera_exif: Some(phoenix_media::exif_meta::CameraExif {
                make: Some("Canon".into()),
                model: Some("Canon EOS R5".into()),
                lens_model: Some("RF 50mm F1.2L USM".into()),
                iso: Some(400),
                aperture: Some(1.4),
                exposure_secs: Some(0.002),
                exposure_label: Some("1/500 s".into()),
                focal_length_mm: Some(50.0),
                focal_length_35mm: None,
                taken_at: Some("2026-06-15 10:00:00".into()),
                gps_latitude: None,
                gps_longitude: None,
                gps_altitude_m: None,
            }),
            ..InspectorExtraMeta::default()
        });
        let mut rt = Runtime::new(state, view, (420.0, 1800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("camera-exif-section").is_some());
        assert!(rt.find("camera-exif-head").is_some());
        assert!(rt.find("camera-exif-0").is_some());
        assert!(
            rt.find("camera-exif-location").is_none(),
            "Location row must stay hidden when GPS coordinates are absent"
        );
    }

    #[test]
    fn camera_exif_section_renders_location_row_with_copy_and_maps_actions() {
        let mut state = state_with_item();
        state.inspector_extra = Some(InspectorExtraMeta {
            camera_exif: Some(phoenix_media::exif_meta::CameraExif {
                gps_latitude: Some(35.6762),
                gps_longitude: Some(139.6503),
                gps_altitude_m: Some(42.0),
                ..phoenix_media::exif_meta::CameraExif::default()
            }),
            ..InspectorExtraMeta::default()
        });
        let mut rt = Runtime::new(state, view, (420.0, 1800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("camera-exif-section").is_some());
        assert!(rt.find("camera-exif-location").is_some());
        assert!(rt.find("camera-exif-location-copy").is_some());
        assert!(rt.find("camera-exif-location-open-maps").is_some());

        click(&mut rt, "camera-exif-location-copy");
        assert_eq!(rt.state.status_toast.as_deref(), Some("Copied coordinates"));
    }

    #[test]
    fn preview_card_shows_set_and_reset_thumbnail_actions_outside_trash() {
        // Plain static images do not offer custom thumbnail override buttons.
        let mut rt_img = Runtime::new(
            state_with_item(),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt_img.frame(0.0);
        assert!(
            rt_img.presented("inspector-thumb-actions").is_none(),
            "plain static images must not show Set Thumbnail / Reset Thumbnail"
        );

        // Non-image items (videos, documents, 3D, fonts) show cover/thumbnail controls outside Trash.
        let mut video_state = state_with_item();
        video_state.selected_item_detail.as_mut().unwrap().kind = MediaKind::Video;
        let mut rt = Runtime::new(video_state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("inspector-thumb-actions").is_some());
        assert!(rt.presented("inspector-set-thumbnail").is_some());
        assert!(rt.presented("inspector-reset-thumbnail").is_some());

        // Clicking Reset Thumbnail without a live library surfaces the expected toast.
        click(&mut rt, "inspector-reset-thumbnail");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Open a Suzaku library to reset a thumbnail")
        );

        // In Trash view, custom thumbnail controls are hidden even for videos.
        rt.state.trash_view = true;
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(rt.presented("inspector-thumb-actions").is_none());
    }

    #[test]
    fn rating_stars_preview_half_active_on_hover_and_lock_in_on_click() {
        let mut state = state_with_item();
        state.selected_item_detail.as_mut().unwrap().rating = 0;
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let theme = PhoenixTheme::for_mode(true);
        // Hover star 4 (index 3) -> stars 1..=4 preview half-active gold.
        let (sx, sy) = rt.find("rating-star-3").expect("4th rating star");
        rt.pointer_move(sx, sy);
        rt.frame(0.0);
        assert_eq!(rt.state.hovered_rating_star, Some(4));
        let (glyph, color) = rating_star_visual(2, 0, rt.state.hovered_rating_star, &theme);
        assert_eq!(glyph.name, assets::STAR_FILLED.name);
        assert!((color.a - 0.55).abs() < 0.01);
        let (glyph_after, _) = rating_star_visual(4, 0, rt.state.hovered_rating_star, &theme);
        assert_eq!(glyph_after.name, assets::STAR_OUTLINE.name);

        // Clicking locks in rating 4 and clears hover preview.
        click(&mut rt, "rating-star-3");
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 4);
        assert_eq!(rt.state.hovered_rating_star, None);
    }

    #[test]
    fn folder_pills_show_full_parent_path_and_center_with_label() {
        let mut state = state_with_item();
        state.folders = vec![
            phoenix_core::Folder {
                id: FolderId(1),
                eagle_id: None,
                parent_id: None,
                name: "Anime".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                item_count: 10,
                unseen_count: 0,
                cover_item_id: None,
                pinned: false,
                eagle_extra_json: None,
            },
            phoenix_core::Folder {
                id: FolderId(2),
                eagle_id: None,
                parent_id: Some(FolderId(1)),
                name: "Oshi no Ko".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                item_count: 5,
                unseen_count: 0,
                cover_item_id: None,
                pinned: false,
                eagle_extra_json: None,
            },
            phoenix_core::Folder {
                id: FolderId(3),
                eagle_id: None,
                parent_id: Some(FolderId(2)),
                name: "Ai Hoshino".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                item_count: 3,
                unseen_count: 0,
                cover_item_id: None,
                pinned: false,
                eagle_extra_json: None,
            },
        ];
        state.selected_item_detail.as_mut().unwrap().folders = vec![FolderId(3)];
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let texts = texts_under(&rt, "folder-pill-3");
        assert!(
            texts.iter().any(|t| t == "Anime / Oshi no Ko / Ai Hoshino"),
            "folder pill must display full ancestor path, got {texts:?}"
        );
        let (label_rect, _) = rt.presented("kv-folders-label").expect("folders label");
        let (pill_rect, _) = rt.presented("folder-pill-3").expect("folder pill");
        let label_cy = label_rect[1] + label_rect[3] * 0.5;
        let pill_cy = pill_rect[1] + pill_rect[3] * 0.5;
        assert!(
            (label_cy - pill_cy).abs() < 1.0,
            "Folders label must vertically align with folder pill: label_cy={label_cy} pill_cy={pill_cy}"
        );
    }

    #[test]
    fn similar_more_count_is_clickable_and_starts_similar_search() {
        let mut state = state_with_item();
        let mut extra = extra_meta();
        extra.similar_paths = vec![PathBuf::from("/tmp/sim-1.jpg")];
        extra.similar_more_count = 19;
        state.inspector_extra = Some(extra);
        state.viewer_open = true;
        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt.presented("similar-more").is_some());
        click(&mut rt, "similar-more");
        assert!(
            !rt.state.viewer_open,
            "clicking +N more should close lightbox viewer to reveal results"
        );
        assert!(
            rt.state.filter_ui.image_note.is_some() || rt.state.filter_ui.image_busy,
            "clicking +N more must invoke start_image_search"
        );
    }

    #[test]
    fn relocking_active_folder_or_subfolder_hides_folder_inspector_metadata_and_reveal() {
        let mut state = DesktopState {
            inspector_open: true,
            active_view: ActiveView::SetDetail,
            active_folder: Some(FolderId(2)),
            folders: vec![
                phoenix_core::Folder {
                    id: FolderId(1),
                    eagle_id: None,
                    parent_id: None,
                    name: "Vault".into(),
                    description: Some("Top-secret vault notes".into()),
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 2,
                    item_count: 4,
                    eagle_extra_json: Some(r#"{"password":"vault-pw"}"#.into()),
                },
                phoenix_core::Folder {
                    id: FolderId(2),
                    eagle_id: None,
                    parent_id: Some(FolderId(1)),
                    name: "Subfolder".into(),
                    description: Some("Secret subfolder notes".into()),
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 1,
                    item_count: 3,
                    eagle_extra_json: None,
                },
            ],
            ..DesktopState::default()
        };
        state.folder_meta.insert(
            FolderId(1),
            crate::state::FolderDisplayMeta {
                cover_path: Some(std::path::PathBuf::from("/secret/vault-cover.jpg")),
                recursive_item_count: 7,
                child_count: 1,
                ..Default::default()
            },
        );
        state.folder_meta.insert(
            FolderId(2),
            crate::state::FolderDisplayMeta {
                cover_path: Some(std::path::PathBuf::from("/secret/sub-cover.jpg")),
                recursive_item_count: 3,
                ..Default::default()
            },
        );
        state.touch_folder_tree();
        assert!(state.try_unlock_folder(FolderId(1), "vault-pw"));

        let mut rt = Runtime::new(state, view, (420.0, 1200.0), Env::new(true, 1.0));
        rt.frame(0.0);
        // While unlocked, the folder inspector displays the folder panel and reveal action.
        assert!(rt.presented("folder-panel").is_some());
        assert!(rt.presented("folder-cover").is_some());
        assert!(rt.presented("folder-description-input").is_some());
        assert!(rt.presented("inspector-folder-reveal").is_some());

        // Re-locking the active subfolder immediately switches Inspector to Empty so no cover,
        // notes, counts, or Explorer reveal button can leak locked folder data.
        rt.state.lock_folder_again(FolderId(2));
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(rt.presented("folder-panel").is_none());
        assert!(rt.presented("folder-cover").is_none());
        assert!(rt.presented("folder-description-input").is_none());
        assert!(rt.presented("inspector-folder-reveal").is_none());

        // Same when viewing the directly protected folder itself in SetsGrid.
        rt.state.active_view = ActiveView::SetsGrid;
        rt.state.active_folder = Some(FolderId(1));
        rt.invalidate();
        rt.frame(1.0);
        rt.frame(2.0);
        assert!(rt.presented("folder-panel").is_none());
        assert!(rt.presented("folder-cover").is_none());
        assert!(rt.presented("folder-description-input").is_none());
        assert!(rt.presented("inspector-folder-reveal").is_none());
    }

    #[test]
    fn inspector_export_opens_url_bookmark_in_browser_and_blocks_unsafe_and_locked() {
        crate::bookmark_preview::clear_cache();
        let dir =
            std::env::temp_dir().join(format!("suzaku-inspector-bookmark-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let valid_path = dir.join("valid.url");
        std::fs::write(
            &valid_path,
            "[InternetShortcut]\r\nURL=https://rust-lang.org/\r\n",
        )
        .expect("write valid bookmark");

        let make_state = |path: &std::path::Path, folders: Vec<Folder>| {
            let mut state = state_with_item();
            state.folders = folders;
            let locked_ids: Vec<FolderId> = state.folders.iter().map(|f| f.id).collect();
            if let Some(detail) = state.selected_item_detail.as_mut() {
                detail.ext = "url".to_string();
                detail.kind = MediaKind::Other;
                detail.folders = locked_ids.clone();
            }
            state.patch_item(ItemId(7), |item| {
                item.ext = "url".to_string();
                item.kind = MediaKind::Other;
                item.folders = locked_ids;
            });
            state
                .item_media_paths
                .insert(ItemId(7), (path.to_path_buf(), 0));
            state.touch_folder_tree();
            state
        };

        // 1. Valid https:// bookmark shows "Open in Browser" and never calls tx.open_path.
        let mut rt = Runtime::new(
            make_state(&valid_path, Vec::new()),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let export_btn = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("inspector-export"))
            .expect("inspector-export button");
        assert_eq!(export_btn.label.as_deref(), Some("Open in Browser"));
        click(&mut rt, "inspector-export");
        assert!(
            rt.take_path_requests().is_empty(),
            "inspector-export must never call raw tx.open_path on a .url file"
        );
        let toast = rt.state.status_toast.as_deref().unwrap_or("");
        assert!(
            toast.contains("rust-lang.org"),
            "expected browser open toast, got {toast:?}"
        );

        // 2. Disallowed scheme (file://) is rejected and never invokes tx.open_path.
        let bad_path = dir.join("evil.url");
        std::fs::write(
            &bad_path,
            "[InternetShortcut]\r\nURL=file:///etc/passwd\r\n",
        )
        .expect("write evil bookmark");
        let mut rt = Runtime::new(
            make_state(&bad_path, Vec::new()),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        click(&mut rt, "inspector-export");
        assert!(rt.take_path_requests().is_empty());
        let toast = rt.state.status_toast.as_deref().unwrap_or("");
        assert!(
            toast.contains("file") && toast.contains("only http:// and https://"),
            "expected blocked scheme toast, got {toast:?}"
        );

        // 3. Locked folder refuses opening the bookmark and never invokes tx.open_path.
        let locked_folder = Folder {
            id: FolderId(88),
            eagle_id: None,
            parent_id: None,
            name: "Vault".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 1,
            eagle_extra_json: Some(r#"{"password":"vault-hash"}"#.into()),
        };
        let mut rt = Runtime::new(
            make_state(&valid_path, vec![locked_folder]),
            view,
            (420.0, 1200.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        click(&mut rt, "inspector-export");
        assert!(rt.take_path_requests().is_empty());
        let toast = rt.state.status_toast.as_deref().unwrap_or("");
        assert!(
            toast.to_ascii_lowercase().contains("unlock"),
            "locked folder bookmark must refuse open, got {toast:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        crate::bookmark_preview::clear_cache();
    }

    #[test]
    fn ocr_section_displays_text_copies_collapses_and_honours_read_only() {
        let mut state = state_with_item();
        state.inspector_ocr_collapsed = false;
        state.inspector_extra = Some(crate::state::InspectorExtraMeta {
            ocr_text: Some("Invoice #4092 — Total $128.00".to_string()),
            ocr_indexed: true,
            ..Default::default()
        });

        let mut rt = Runtime::new(state, view, (420.0, 1400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);

        let ocr_node = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("inspector-ocr-text"))
            .expect("inspector-ocr-text must be rendered");
        assert_eq!(
            ocr_node.text.as_deref(),
            Some("Invoice #4092 — Total $128.00")
        );

        // One-click Copy copies extracted text and sets toast.
        click(&mut rt, "inspector-ocr-copy");
        assert_eq!(rt.state.status_toast.as_deref(), Some("Copied image text"));

        // Collapse hides the body and actions; expanding brings them back.
        click(&mut rt, "inspector-ocr-toggle");
        assert!(rt.state.inspector_ocr_collapsed);
        assert!(
            rt.find("inspector-ocr-text").is_none(),
            "collapsed OCR section must hide text body"
        );
        click(&mut rt, "inspector-ocr-toggle");
        assert!(!rt.state.inspector_ocr_collapsed);
        assert!(rt.find("inspector-ocr-text").is_some());

        // Re-run OCR in Read-Only Mode renders disabled with no active click handler,
        // and the underlying guard refuses writes with a toast.
        rt.state.prefs.read_only_mode = true;
        rt.state.status_toast = None;
        rt.invalidate();
        rt.frame(0.0);
        let rerun = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("inspector-ocr-rerun"))
            .expect("inspector-ocr-rerun must be rendered");
        assert!(
            !rerun.focusable && rerun.opacity < 0.9,
            "Re-run OCR must be disabled in Read-Only Mode"
        );
        click(&mut rt, "inspector-ocr-rerun");
        assert!(
            rt.state.status_toast.is_none(),
            "disabled Re-run OCR button must not fire click handler"
        );
        rt.state.rerun_item_ocr(ItemId(1));
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .contains("Read-only"),
            "expected read-only guard toast, got {:?}",
            rt.state.status_toast
        );
    }

    #[test]
    fn ocr_section_bounds_long_text_links_settings_and_disables_rerun_when_blocked() {
        let long_text = (0..40)
            .map(|i| format!("Line {i}: dense screenshot OCR line with many words"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = state_with_item();
        let item_id = state.selected_item.expect("selected item");
        state.inspector_ocr_collapsed = false;
        state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
            enabled: true,
            probed: true,
            available: true,
            engine_label: "Test OCR".to_string(),
            ..Default::default()
        });
        state.inspector_extra = Some(crate::state::InspectorExtraMeta {
            ocr_text: Some(long_text),
            ocr_indexed: true,
            ..Default::default()
        });

        let mut rt = Runtime::new(state, view, (420.0, 1400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);

        let (box_rect, _) = rt
            .presented("inspector-ocr-box")
            .expect("inspector-ocr-box must exist");
        assert!(
            box_rect[3] <= 161.0,
            "collapsed OCR text box must be height-capped, got {}",
            box_rect[3]
        );
        assert!(
            rt.find("inspector-ocr-expand-toggle").is_some(),
            "long OCR text must expose Show more toggle"
        );

        // Expand increases height cap cleanly, and collapsing restores it.
        click(&mut rt, "inspector-ocr-expand-toggle");
        rt.frame(1.0);
        assert_eq!(rt.state.inspector_ocr_expanded_item, Some(item_id));
        let (expanded_rect, _) = rt
            .presented("inspector-ocr-box")
            .expect("expanded inspector-ocr-box");
        assert!(
            expanded_rect[3] > box_rect[3] && expanded_rect[3] <= 421.0,
            "expanded OCR box should grow within bounded cap, got {} -> {}",
            box_rect[3],
            expanded_rect[3]
        );

        // Unprobed engine shows a neutral Checking… state rather than Unavailable or settings CTA.
        rt.state.inspector_extra = Some(crate::state::InspectorExtraMeta {
            ocr_text: None,
            ocr_indexed: false,
            ..Default::default()
        });
        rt.state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
            enabled: true,
            probed: false,
            available: false,
            ..Default::default()
        });
        rt.invalidate();
        rt.frame(1.0);
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("inspector-ocr-status"))
                .and_then(|e| e.text)
                .as_deref(),
            Some("Checking…"),
            "unprobed OCR status badge must say Checking…, not Unavailable"
        );
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("inspector-ocr-empty"))
                .and_then(|e| e.text)
                .as_deref(),
            Some("Checking local OCR engine…")
        );
        assert!(
            rt.find("inspector-ocr-open-settings").is_none(),
            "unprobed state must not prematurely prompt Open OCR Settings"
        );

        // Unavailable engine disables Re-run OCR even when text exists, and when unindexed
        // exposes Open OCR Settings pointing directly to Settings → AI Models → Local.
        rt.state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
            enabled: true,
            probed: true,
            available: false,
            engine_label: "No local OCR engine detected".to_string(),
            setup_hint: Some("Install Tesseract".to_string()),
            ..Default::default()
        });
        rt.invalidate();
        rt.frame(1.0);
        let rerun_unavail = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("inspector-ocr-rerun"))
            .expect("rerun button");
        assert!(
            !rerun_unavail.focusable && rerun_unavail.opacity < 0.9,
            "Re-run OCR must be disabled when engine is unavailable"
        );
        assert!(
            rt.find("inspector-ocr-open-settings").is_some(),
            "unavailable notice must offer Open OCR Settings"
        );
        click(&mut rt, "inspector-ocr-open-settings");
        assert!(rt.state.settings_open);
        assert_eq!(rt.state.settings_tab, SettingsTab::AiModels);
        assert_eq!(rt.state.ai_ui.section, crate::ai_settings::AiSection::Local);

        // Paused notice also offers Open OCR Settings.
        rt.state.settings_open = false;
        rt.state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
            enabled: true,
            paused: true,
            probed: true,
            available: true,
            engine_label: "Test OCR".to_string(),
            ..Default::default()
        });
        rt.invalidate();
        rt.frame(1.0);
        assert!(
            rt.find("inspector-ocr-open-settings").is_some(),
            "paused notice must offer Open OCR Settings"
        );

        // Running OCR disables Re-run OCR.
        rt.state.ocr_running_item = Some(item_id);
        rt.invalidate();
        rt.frame(1.0);
        let rerun_running = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("inspector-ocr-rerun"))
            .expect("rerun button while running");
        assert!(
            !rerun_running.focusable && rerun_running.opacity < 0.9,
            "Re-run OCR must be disabled while scanning"
        );

        // Locked library disables Re-run OCR.
        rt.state.ocr_running_item = None;
        rt.state.lock.locked = true;
        rt.invalidate();
        rt.frame(1.0);
        let rerun_locked = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("inspector-ocr-rerun"))
            .expect("rerun button while locked");
        assert!(
            !rerun_locked.focusable && rerun_locked.opacity < 0.9,
            "Re-run OCR must be disabled when library is locked"
        );
    }

    #[test]
    fn accepting_suggested_tag_refreshes_tag_popup_cache() {
        let mut s = DesktopState::default();
        let item_id = ItemId(1);
        let tag_a = TagId(10);
        let tag_b = TagId(11);
        s.tag_catalog.insert(
            tag_a,
            crate::state::TagDisplayInfo {
                name: "sunset".to_string(),
                group: String::new(),
            },
        );
        s.tag_catalog.insert(
            tag_b,
            crate::state::TagDisplayInfo {
                name: "sunrise".to_string(),
                group: String::new(),
            },
        );
        let mut item = sample_item();
        item.id = item_id;
        item.tags = vec![
            TagAssignment {
                tag_id: tag_a,
                suggested: true,
                provenance: phoenix_core::Provenance {
                    source: "ai".into(),
                    updated_at_ms: 0,
                    confidence_bps: Some(9200),
                },
            },
            TagAssignment {
                tag_id: tag_b,
                suggested: true,
                provenance: phoenix_core::Provenance {
                    source: "ai".into(),
                    updated_at_ms: 0,
                    confidence_bps: Some(8800),
                },
            },
        ];
        s.selected_item = Some(item_id);
        s.selected_item_detail = Some(item);
        s.tag_field_focus(crate::tag_suggest::TagFieldTarget::Item(item_id), true);
        s.inspector_tag_input = "sun".to_string();
        s.tag_field_typed();
        assert_eq!(s.tag_popup_cached_rows().len(), 2);

        accept_tag(&mut s, tag_a);
        assert_eq!(
            s.tag_popup_cached_rows()
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            vec![tag_b],
            "accept_tag must immediately exclude the newly confirmed tag from cached popup rows"
        );

        accept_all_suggested(&mut s);
        assert!(
            s.tag_popup_cached_rows().is_empty(),
            "accept_all_suggested must refresh cached popup rows"
        );
    }
}
