//! The Actions panel: the list of saved actions with search and Run, the empty state, the
//! template page and the action editor (name, icon, colour, an ordered and draggable list of
//! steps with their parameters, an optional keyboard shortcut).

use std::collections::HashSet;
use std::rc::Rc;

use rune::{
    Align, Color, Cx, DragPayload, El, FileDialogOptions, Key, KeyEvent, PayloadHoverPhase,
    ScrollSpec, TextEdit, Tx, col, el, icon, row, text, text_input,
};

use crate::actions::{
    ACTION_COLORS, ACTION_ICON_KEYS, ActionDef, EditorDraft, MAX_NAME_CHARS, PanelView, StepDraft,
    StepKind, TEMPLATES, expand_rename_pattern,
};
use crate::assets;
use crate::command_palette::{
    modal_button, modal_header, modal_panel, modal_scrim, section_label, with_alpha,
};
use crate::dialogs::{PickRow, PickTarget, hex_color};
use crate::state::{DesktopState, KeyChord};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_CONTROL, TYPE_CONTROL_MEDIUM, TYPE_META, TYPE_META_MEDIUM,
    TYPE_MICRO, TYPE_MICRO_CONTROL,
};

/// Panel width; shrinks in a narrow window.
const PANEL_WIDTH: f32 = 580.0;
const WINDOW_MARGIN: f32 = 20.0;
/// Rows of the folder picker inside a step.
const FOLDER_PICK_ROWS: usize = 4;

/// The glyph of the header button, the panel and the empty state: three linked steps.
pub static ACTIONS_GLYPH: rune::Icon = rune::Icon::svg(
    "actions-flow",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="6" cy="6" r="2.4"/><circle cx="18" cy="12" r="2.4"/><circle cx="6" cy="18" r="2.4"/><path d="M8.4 6h3.6a3 3 0 0 1 3 3v.6"/><path d="M8.4 18h3.6a3 3 0 0 0 3-3v-.6"/></svg>"#,
);

/// Six dots: the grab handle of a draggable step.
static GRIP_GLYPH: rune::Icon = rune::Icon::svg(
    "actions-grip",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round"><path d="M9 6h.01M15 6h.01M9 12h.01M15 12h.01M9 18h.01M15 18h.01"/></svg>"#,
);

/// The drag payload of a step handle: the step's current index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StepDrag(usize);

// ── Icons ──────────────────────────────────────────────────────────────────────────────────

/// The asset behind an action icon key.
pub fn action_icon(key: &str) -> &'static rune::Icon {
    match key {
        "sparkle" => &assets::SPARKLE,
        "tag" => &assets::TAG_ICON,
        "folder" => &assets::FOLDER_SIMPLE,
        "star" => &assets::STAR_FILLED,
        "heart" => &assets::HEART_FILLED,
        "eye" => &assets::EYE_DOT,
        "trash" => &assets::TRASH,
        "puzzle" => &assets::PUZZLE,
        "refresh" => &assets::REFRESH,
        _ => &assets::BOLT,
    }
}

fn step_icon(kind: StepKind) -> &'static rune::Icon {
    match kind {
        StepKind::AddTags => &assets::TAG_ICON,
        StepKind::RemoveTags => &assets::TAG_OFF,
        StepKind::SetRating => &assets::STAR_FILLED,
        StepKind::ClearRating => &assets::STAR_OUTLINE,
        StepKind::AddToFolder | StepKind::MoveToFolder | StepKind::RemoveFromFolder => {
            &assets::FOLDER_SIMPLE
        }
        StepKind::SetAnnotation => &assets::CAPTIONS,
        StepKind::SetUrl => &assets::EXTERNAL_LINK,
        StepKind::SetFavourite => &assets::HEART_FILLED,
        StepKind::SetSeen => &assets::EYE_DOT,
        StepKind::Rename => &assets::SPARKLE,
        StepKind::MoveToTrash => &assets::TRASH,
        StepKind::RunPlugin => &assets::PUZZLE,
    }
}

/// The tint of an action's tile: its colour, or the accent.
fn tint(theme: &PhoenixTheme, color: Option<&str>) -> Color {
    color.map_or(theme.accent, hex_color)
}

fn tile(key: String, glyph: &'static rune::Icon, color: Option<&str>, theme: &PhoenixTheme) -> El {
    let base = tint(theme, color);
    el().key(key)
        .size(32.0, 32.0)
        .radius(ui::RADIUS_CONTROL)
        .center()
        .fill(with_alpha(base, if theme.dark { 0.20 } else { 0.14 }))
        .border(1.0, with_alpha(base, 0.38))
        .child(icon(glyph, ui::ICON_ROW).color(base))
}

// ── Open / close ───────────────────────────────────────────────────────────────────────────

fn close_panel(state: &mut DesktopState) {
    // Escape in a sub-page steps back to the list first.
    if state.actions.view == PanelView::List {
        state.close_actions_panel();
    } else {
        state.actions.view = PanelView::List;
        state.actions.editor = None;
    }
}

fn close_all(state: &mut DesktopState) {
    state.close_actions_panel();
}

/// Starts a new, empty action.
pub fn open_new_editor(state: &mut DesktopState) {
    state.actions.editor = Some(EditorDraft::new_blank());
    state.actions.view = PanelView::Editor;
    state.actions.notice = None;
}

fn open_edit_editor(state: &mut DesktopState, id: &str) {
    if let Some(def) = state.actions.list.iter().find(|a| a.id == id) {
        state.actions.editor = Some(EditorDraft::from_def(def, true));
        state.actions.view = PanelView::Editor;
        state.actions.notice = None;
    }
}

fn open_template_editor(state: &mut DesktopState, index: usize) {
    if let Some(template) = TEMPLATES.get(index) {
        state.actions.editor = Some(EditorDraft::from_def(&template.into_action(), false));
        state.actions.view = PanelView::Editor;
        state.actions.notice = None;
    }
}

/// Toggles the panel (the header button, the palette entry and the shortcut).
pub fn toggle_actions_panel(state: &mut DesktopState) {
    if state.actions.open {
        state.close_actions_panel();
    } else {
        state.open_actions_panel();
    }
}

// ── Keyboard ───────────────────────────────────────────────────────────────────────────────

/// Takes the key press as the editor's shortcut while one is being recorded. `true` when the
/// key was consumed.
pub fn capture_shortcut_key(state: &mut DesktopState, event: &KeyEvent) -> bool {
    let Some(draft) = state
        .actions
        .editor
        .as_mut()
        .filter(|d| d.capturing_shortcut)
    else {
        return false;
    };
    if matches!(&event.key, Key::Escape) {
        draft.capturing_shortcut = false;
        return true;
    }
    let Some(chord) = KeyChord::from_key_event(event) else {
        return true;
    };
    let id = draft.id.clone();
    let check = state.check_action_shortcut(&chord, id.as_deref());
    if let Some(draft) = state.actions.editor.as_mut() {
        match check {
            Ok(()) => {
                draft.shortcut = Some(chord);
                draft.error = None;
            }
            Err(e) => draft.error = Some(e),
        }
        draft.capturing_shortcut = false;
    }
    true
}

/// The global "busy" chip(s) with Cancel buttons: shown while a batch action (or big Undo / Redo)
/// and/or an offscreen moodboard export is running on a background worker, so the user can monitor
/// live progress and stop it from any view. `None` when nothing runs.
pub fn busy_chip(
    state: &DesktopState,
    theme: &PhoenixTheme,
    left_x: f32,
    span_w: f32,
    top_y: f32,
) -> Option<El> {
    let mut pills: Vec<El> = Vec::new();

    if state.actions.running {
        let line = match &state.actions.progress {
            Some(progress) => progress.describe(&state.actions.run_label),
            None => state.actions.run_label.clone(),
        };
        let cancelling = state
            .actions
            .progress
            .as_ref()
            .is_some_and(|p| p.cancel.load(std::sync::atomic::Ordering::SeqCst));
        pills.push(
            row()
                .key("actions-busy")
                .role("status")
                .label(line.clone())
                .h(32.0)
                .pl(14.0)
                .pr(8.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .radius(16.0)
                .fill(theme.glass_bg)
                .backdrop_blur(22.0)
                .border(1.0, theme.border)
                .child(icon(&ACTIONS_GLYPH, 13.0).color(theme.accent))
                .child(
                    text(line)
                        .key("actions-busy-text")
                        .font(TYPE_META)
                        .color(theme.text_primary),
                )
                .child(
                    el().key("actions-busy-cancel")
                        .h(22.0)
                        .px(9.0)
                        .center()
                        .radius(11.0)
                        .role("button")
                        .label("Cancel the running action")
                        .help("Stop after the current chunk; what was applied stays and can be undone")
                        .focusable(true)
                        .press_scale(0.96)
                        .opacity(if cancelling { 0.5 } else { 1.0 })
                        .fill(theme.ctl_strong)
                        .hover_brightness(1.08)
                        .on_press(|s: &mut DesktopState| s.cancel_running_action())
                        .child(
                            text(if cancelling { "Stopping…" } else { "Cancel" })
                                .font(TYPE_MICRO_CONTROL)
                                .color(theme.text_primary),
                        ),
                ),
        );
    }

    if let Some((line, cancelling)) = state.board.export_status_chip() {
        let mut cancel_btn = el()
            .key("board-export-busy-cancel")
            .h(22.0)
            .px(9.0)
            .center()
            .radius(11.0)
            .role("button")
            .label(if cancelling {
                "Stopping moodboard export"
            } else {
                "Cancel moodboard export"
            })
            .help("Stop the running moodboard export without keeping a partial file")
            .focusable(!cancelling)
            .opacity(if cancelling { 0.5 } else { 1.0 })
            .fill(theme.ctl_strong)
            .child(
                text(if cancelling { "Stopping…" } else { "Cancel" })
                    .font(TYPE_MICRO_CONTROL)
                    .color(theme.text_primary),
            );
        if !cancelling {
            cancel_btn = cancel_btn
                .press_scale(0.96)
                .hover_brightness(1.08)
                .on_press(|s: &mut DesktopState| s.request_cancel_board_export());
        }
        pills.push(
            row()
                .key("board-export-busy")
                .role("status")
                .label(line.clone())
                .h(32.0)
                .pl(14.0)
                .pr(8.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .radius(16.0)
                .fill(theme.glass_bg)
                .backdrop_blur(22.0)
                .border(1.0, theme.border)
                .child(icon(&assets::EXPORT, 13.0).color(theme.accent))
                .child(
                    text(line)
                        .key("board-export-busy-text")
                        .font(TYPE_META)
                        .color(theme.text_primary),
                )
                .child(cancel_btn),
        );
    }

    if pills.is_empty() {
        return None;
    }

    let gap = 6.0;
    let total_h = pills.len() as f32 * 32.0 + pills.len().saturating_sub(1) as f32 * gap;
    let mut stack = col()
        .key("actions-busy-layer")
        .absolute(left_x, top_y)
        .w(span_w.max(0.0))
        .h(total_h)
        .gap(gap)
        .items_center()
        .raise();
    for pill in pills {
        stack = stack.child(pill);
    }
    Some(stack)
}

/// The row the arrow keys highlighted, when it is still among the matches.
pub fn highlighted_action(state: &DesktopState) -> Option<String> {
    let id = state.actions.highlight.as_ref()?;
    state
        .actions_matching_search()
        .iter()
        .any(|a| &a.id == id)
        .then(|| id.clone())
}

/// Enter in the search box: runs the row the arrow keys highlighted. With no visible
/// highlight nothing runs, so Enter right after opening the panel never fires (or trashes)
/// the first action by accident.
fn run_highlighted(state: &mut DesktopState) {
    if let Some(id) = highlighted_action(state) {
        state.run_action_by_id(&id);
    } else {
        state.actions.notice = Some("Use Up / Down to pick an action, then Enter".to_string());
    }
}

/// Moves the highlight `delta` rows through the matching actions (clamped, no wrap).
fn move_highlight(state: &mut DesktopState, delta: isize) {
    let ids: Vec<String> = state
        .actions_matching_search()
        .iter()
        .map(|a| a.id.clone())
        .collect();
    if ids.is_empty() {
        state.actions.highlight = None;
        return;
    }
    let current = highlighted_action(state).and_then(|id| ids.iter().position(|a| *a == id));
    let next = match current {
        None if delta > 0 => 0,
        None => ids.len() - 1,
        Some(i) => (i as isize + delta).clamp(0, ids.len() as isize - 1) as usize,
    };
    state.actions.highlight = Some(ids[next].clone());
}

/// Up / Down inside the search field (it keeps them for itself, so the window guard never
/// sees them): move the highlight.
fn search_input_key(state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return false;
    }
    match &ev.key {
        Key::Down => move_highlight(state, 1),
        Key::Up => move_highlight(state, -1),
        _ => return false,
    }
    true
}

/// Window-level key guard while the panel is open: nothing may reach the grid behind it
/// (arrows, Home / End, Enter, `Delete`, `0`–`5`, …). Keys a focused text field handles itself
/// fall through as `false`; Tab / Enter / Space on a focused panel control too (they press it).
pub fn panel_key(state: &mut DesktopState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if state.matches_shortcut(crate::state::ShortcutAction::OpenActions, ev) {
        state.close_actions_panel();
        return true;
    }
    let plain = !(ev.mods.cmd || ev.mods.ctrl || ev.mods.alt);
    let on_list = state.actions.view == PanelView::List;
    let focused = tx.focused();
    match &ev.key {
        Key::Escape => {
            close_panel(state);
            return true;
        }
        Key::Up | Key::Down if plain && on_list => {
            move_highlight(state, if matches!(&ev.key, Key::Down) { 1 } else { -1 });
            return true;
        }
        // Enter runs the highlighted action from the search field, or when focus has drifted off
        // the panel's own controls (an Enter on a focused panel button presses that button).
        Key::Enter
            if plain
                && on_list
                && (focused == Some("actions-search")
                    || !focused.is_some_and(|k| k.starts_with("actions-"))) =>
        {
            run_highlighted(state);
            return true;
        }
        _ => {}
    }
    if focused.is_some_and(crate::is_text_field_key) {
        return false;
    }
    let on_control = focused.is_some_and(|k| k.starts_with("actions-"));
    if on_control && plain && matches!(&ev.key, Key::Tab | Key::Enter) {
        return false;
    }
    if on_control && plain && matches!(&ev.key, Key::Text(t) if t == " ") {
        return false;
    }
    // Focus drifted off the panel: take it back and swallow the key.
    tx.focus_when_shown(
        if on_list {
            "actions-search"
        } else {
            "actions-name"
        },
        false,
    );
    true
}

/// Runs the action bound to `event`, when there is one. `true` when the key was consumed.
pub fn run_shortcut_key(state: &mut DesktopState, event: &KeyEvent) -> bool {
    if !(event.mods.ctrl || event.mods.cmd || event.mods.alt) {
        return false;
    }
    state.ensure_actions_loaded();
    // A chord a built-in or a rebindable shortcut owns (an action saved before it was taken)
    // never shadows it.
    if state.event_is_taken_by_app(event) {
        return false;
    }
    let Some(id) = state.action_for_shortcut(event) else {
        return false;
    };
    state.run_action_by_id(&id);
    true
}

// ── The panel ──────────────────────────────────────────────────────────────────────────────

/// The modal, over a dimmed scrim.
pub fn actions_panel_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    let (window_w, window_h) = cx.window_size();
    let width = PANEL_WIDTH.min((window_w - 2.0 * WINDOW_MARGIN).max(320.0));
    let max_h = (window_h - 2.0 * WINDOW_MARGIN).max(280.0);
    // Room for the scrolling body: the window minus the margins, header and footer.
    let body_h = (window_h - 2.0 * WINDOW_MARGIN - 170.0).clamp(150.0, 720.0);
    let panel = match state.actions.view {
        PanelView::List => list_page(state, theme, width, body_h),
        PanelView::Templates => templates_page(state, theme, width, body_h),
        PanelView::Editor => editor_page(state, theme, width, body_h),
    }
    .max_h(max_h);
    modal_scrim("actions-scrim", theme, close_all, panel)
}

fn body_scroll(key: &'static str, max_h: f32) -> El {
    col()
        .key(key)
        .w_full()
        .min_h(0.0)
        .max_h(max_h)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(BODY_EDGE_FADE)
}

/// Blank room below the editor's last row, inside the scroll flow: scrolled to the end, nothing
/// touches the footer's hairline.
const EDITOR_END_PAD: f32 = 20.0;
/// How far the scrolling body fades into its edges, so a chip row cut by the viewport reads as
/// "more below" instead of a chopped row.
const BODY_EDGE_FADE: f32 = 22.0;

fn search_field(edit: &TextEdit, theme: &PhoenixTheme) -> El {
    row()
        .key("actions-search-wrap")
        .w_full()
        .h(32.0)
        .px(10.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(icon(&assets::SEARCH, ui::ICON_INLINE).color(theme.text_tertiary))
        .child(
            text_input(edit, TYPE_CONTROL)
                .key("actions-search")
                .single_line()
                .max_len(60)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .autofocus()
                .label("Search actions")
                .placeholder("Search actions", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(|s: &mut DesktopState| &mut s.actions.search_edit)
                .on_input_key(search_input_key)
                .on_submit(|s: &mut DesktopState, _tx| run_highlighted(s))
                .on_input_key(search_key),
        )
}

/// Keys the focused search field would otherwise take itself: Up / Down move the highlight.
fn search_key(state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return false;
    }
    match &ev.key {
        Key::Up | Key::Down => {
            move_highlight(state, if matches!(&ev.key, Key::Down) { 1 } else { -1 });
            true
        }
        _ => false,
    }
}

fn ghost_icon_button(
    key: String,
    glyph: &'static rune::Icon,
    label: &'static str,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .size(26.0, 26.0)
        .radius(5.0)
        .center()
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .hover_fill(theme.hover)
        .focus_ring(2.0, 1.0, theme.selection)
        .child(icon(glyph, 15.0).color(theme.text_secondary))
        .on_press_tx(on_press)
}

fn chip(
    key: String,
    label: &'static str,
    active: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    el().key(key)
        .h(26.0)
        .px(10.0)
        .radius(13.0)
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .fill(if active {
            with_alpha(theme.accent, 0.18)
        } else {
            theme.ctl
        })
        .hover_fill(if active {
            with_alpha(theme.accent, 0.26)
        } else {
            theme.ctl_strong
        })
        .border(1.0, if active { theme.accent } else { theme.border })
        .focus_ring(2.0, 1.0, theme.selection)
        .child(text(label).font(TYPE_CONTROL_MEDIUM).color(if active {
            theme.text_primary
        } else {
            theme.text_secondary
        }))
        .on_press(on_press)
}

/// The selection line under the header: what a Run would apply to.
fn selection_line(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let n = state.selection_count();
    let (label, color) = if n == 0 {
        (
            "Nothing selected. Select items in the grid, then run an action on them.".to_string(),
            theme.text_tertiary,
        )
    } else {
        (
            format!(
                "Runs on {n} selected {}",
                if n == 1 { "item" } else { "items" }
            ),
            theme.text_secondary,
        )
    };
    text(label)
        .key("actions-selection")
        .font(TYPE_META)
        .color(color)
        .w_full()
        .wrap()
}

fn footer_notice(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    let notice = state.actions.notice.as_ref()?;
    let mut block = col().w_full().gap(ui::GAP_INLINE).child(
        text(notice.clone())
            .key("actions-notice")
            .font(TYPE_MICRO)
            .color(theme.text_secondary)
            .w_full()
            .wrap(),
    );
    if state.actions.pending_import.is_some() {
        block = block.child(
            row()
                .gap(ui::GAP_ROW)
                .child(modal_button(
                    "actions-import-confirm",
                    "Import anyway",
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.confirm_pending_import(),
                ))
                .child(modal_button(
                    "actions-import-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.cancel_pending_import(),
                )),
        );
    }
    Some(block)
}

// ── List page ──────────────────────────────────────────────────────────────────────────────

fn list_page(state: &DesktopState, theme: &PhoenixTheme, width: f32, body_h: f32) -> El {
    let matches = state.actions_matching_search();
    let have_any = !state.actions.list.is_empty();
    let search = search_field(&state.actions.search_edit, theme);

    let mut list = col().key("actions-list").w_full().gap(4.0);
    if !have_any {
        list = list.child(empty_state(theme));
    } else if matches.is_empty() {
        list = list.child(
            text("No action matches your search.")
                .key("actions-no-match")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .px(8.0)
                .py(10.0),
        );
    }
    let can_run = state.selection_count() > 0 && !state.actions.running;
    for def in matches {
        list = list.child(action_row(state, def, can_run, theme));
    }

    modal_panel("actions-panel", width, theme, close_panel)
        .child(modal_header(
            "actions-header",
            "actions-close",
            &ACTIONS_GLYPH,
            "Actions",
            theme,
            close_panel,
        ))
        .child(
            col()
                .key("actions-top")
                .w_full()
                .px(14.0)
                .pt(12.0)
                .pb(4.0)
                .gap(ui::GAP_ROW)
                .child(selection_line(state, theme))
                .child(search),
        )
        .child(
            body_scroll("actions-scroll", body_h.min(420.0))
                .px(14.0)
                .py(6.0)
                .child(list),
        )
        .child(footer(state, theme))
}

fn empty_state(theme: &PhoenixTheme) -> El {
    col()
        .key("actions-empty")
        .w_full()
        .center()
        .gap(ui::GAP_ROW)
        .px(24.0)
        .py(26.0)
        .child(
            el().size(44.0, 44.0)
                .radius(ui::RADIUS_PANEL)
                .center()
                .fill(with_alpha(theme.accent, 0.14))
                .border(1.0, with_alpha(theme.accent, 0.34))
                .child(icon(&ACTIONS_GLYPH, 22.0).color(theme.accent)),
        )
        .child(
            text("No actions yet")
                .key("actions-empty-title")
                .font(ui::TYPE_DISPLAY_SM)
                .color(theme.text_primary),
        )
        .child(
            text(
                "Apply several changes at once. For example, rate a selection, tag it and move it to a folder.",
            )
            .key("actions-empty-body")
            .font(TYPE_META)
            .color(theme.text_secondary)
            .w_full()
            .wrap()
            .align(Align::Center),
        )
        .child(
            text("Undo reverses all steps together.")
                .key("actions-empty-hint")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap()
                .align(Align::Center),
        )
}

fn action_row(state: &DesktopState, def: &ActionDef, can_run: bool, theme: &PhoenixTheme) -> El {
    let id = def.id.clone();
    let highlighted = highlighted_action(state).as_deref() == Some(def.id.as_str());
    let confirming = state.actions.confirm_delete.as_deref() == Some(def.id.as_str());
    let mut controls = row()
        .key(format!("actions-row-controls-{id}"))
        .gap(2.0)
        .center_y();
    if confirming {
        let delete_id = id.clone();
        controls = controls
            .child(
                el().key(format!("actions-row-confirm-{id}"))
                    .h(26.0)
                    .px(10.0)
                    .radius(5.0)
                    .center()
                    .role("button")
                    .label(format!("Confirm delete {}", def.name))
                    .focusable(true)
                    .fill(theme.destructive)
                    .focus_ring(2.0, 1.0, theme.selection)
                    .child(
                        text("Delete")
                            .font(TYPE_CONTROL_MEDIUM)
                            .color(theme.on_accent),
                    )
                    .on_press(move |s: &mut DesktopState| {
                        s.actions.confirm_delete = None;
                        s.delete_action(&delete_id);
                    }),
            )
            .child(chip(
                format!("actions-row-keep-{id}"),
                "Keep",
                false,
                theme,
                |s: &mut DesktopState| s.actions.confirm_delete = None,
            ));
    } else {
        let (edit_id, dup_id, exp_id, del_id, run_id) =
            (id.clone(), id.clone(), id.clone(), id.clone(), id.clone());
        let export_name = def.name.clone();
        controls = controls
            .child(ghost_icon_button(
                format!("actions-row-edit-{id}"),
                &assets::SLIDERS,
                "Edit action",
                theme,
                move |s, _tx| open_edit_editor(s, &edit_id),
            ))
            .child(ghost_icon_button(
                format!("actions-row-duplicate-{id}"),
                &assets::COPY,
                "Duplicate action",
                theme,
                move |s, _tx| s.duplicate_action(&dup_id),
            ))
            .child(ghost_icon_button(
                format!("actions-row-export-{id}"),
                &assets::EXPORT,
                "Export action as a file",
                theme,
                move |s, tx| begin_export(s, tx, &exp_id, &export_name),
            ))
            .child(ghost_icon_button(
                format!("actions-row-delete-{id}"),
                &assets::TRASH,
                "Delete action",
                theme,
                move |s, _tx| s.actions.confirm_delete = Some(del_id.clone()),
            ))
            .child(
                el().key(format!("actions-row-run-{id}"))
                    .h(26.0)
                    .px(12.0)
                    .ml(6.0)
                    .radius(5.0)
                    .center()
                    .role("button")
                    .label(format!("Run {}", def.name))
                    .help(if can_run {
                        "Run on the selected items"
                    } else {
                        "Select items first"
                    })
                    .focusable(true)
                    .fill(if highlighted {
                        theme.accent_fill
                    } else {
                        theme.ctl_strong
                    })
                    .hover_brightness(1.08)
                    .opacity(if can_run { 1.0 } else { 0.5 })
                    .focus_ring(2.0, 1.0, theme.selection)
                    .child(icon(&assets::PLAY_FILLED, 11.0).color(if highlighted {
                        theme.on_accent
                    } else {
                        theme.text_primary
                    }))
                    .child(
                        text("Run")
                            .font(TYPE_CONTROL_MEDIUM)
                            .color(if highlighted {
                                theme.on_accent
                            } else {
                                theme.text_primary
                            })
                            .ml(5.0),
                    )
                    .on_press(move |s: &mut DesktopState| s.run_action_by_id(&run_id)),
            );
    }

    let mut title_row = row().w_full().gap(ui::GAP_ROW).center_y().child(
        text(def.name.clone())
            .key(format!("actions-row-name-{id}"))
            .font(TYPE_BODY_MEDIUM)
            .color(theme.text_primary)
            .shrink()
            .min_w(0.0)
            .truncate(),
    );
    if let Some(chord) = &def.shortcut {
        title_row = title_row.child(
            el().h(18.0)
                .px(6.0)
                .radius(4.0)
                .center()
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text(chord.display_label())
                        .key(format!("actions-row-shortcut-{id}"))
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                ),
        );
    }
    row()
        .key(format!("actions-row-{id}"))
        .w_full()
        .min_h(52.0)
        .px(8.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .checked(highlighted)
        .fill(if highlighted {
            with_alpha(theme.accent, 0.14)
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(theme.hover)
        .child(tile(
            format!("actions-row-tile-{id}"),
            action_icon(&def.icon),
            def.color.as_deref(),
            theme,
        ))
        .child(
            col().grow(1.0).min_w(0.0).gap(2.0).child(title_row).child(
                text(format!(
                    "{} · {}",
                    step_count(def.steps.len()),
                    def.summary()
                ))
                .key(format!("actions-row-summary-{id}"))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .truncate(),
            ),
        )
        .child(controls)
}

fn step_count(n: usize) -> String {
    format!("{n} {}", if n == 1 { "step" } else { "steps" })
}

fn footer(state: &DesktopState, theme: &PhoenixTheme) -> El {
    col()
        .key("actions-footer")
        .w_full()
        .px(14.0)
        .py(12.0)
        .gap(ui::GAP_ROW)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(
            row()
                .key("actions-footer-buttons")
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .child(modal_button(
                    "actions-new",
                    "New Action",
                    state.actions.list.is_empty(),
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| open_new_editor(s),
                ))
                .child(modal_button(
                    "actions-from-template",
                    "Create from Template",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.actions.view = PanelView::Templates;
                        s.actions.notice = None;
                    },
                ))
                .child(el().grow(1.0))
                .child(modal_button(
                    "actions-import",
                    "Import Action…",
                    false,
                    theme,
                    |s: &mut DesktopState, tx: &mut Tx| begin_import(s, tx),
                )),
        )
        .children(footer_notice(state, theme))
}

fn begin_import(state: &mut DesktopState, tx: &mut Tx) {
    state.actions.notice = None;
    state.actions.pending_import = None;
    state.actions.waiting_for_plugins = None;
    let options = FileDialogOptions {
        title: "Import an action".to_string(),
        ..FileDialogOptions::default()
    }
    .filter("Suzaku action", &["json"]);
    tx.open_file(options, |s: &mut DesktopState, result, _tx| match result {
        Ok(Some(path)) => s.import_action_file(&path),
        Ok(None) => {}
        Err(_) => {
            s.actions.notice = Some("No file dialog is available on this system".to_string());
        }
    });
}

fn begin_export(state: &mut DesktopState, tx: &mut Tx, id: &str, name: &str) {
    state.actions.notice = None;
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let options = FileDialogOptions {
        title: "Export action".to_string(),
        file_name: Some(format!("{safe}.suzaku-action.json")),
        ..FileDialogOptions::default()
    }
    .filter("Suzaku action", &["json"]);
    let id = id.to_string();
    tx.save_file(
        options,
        move |s: &mut DesktopState, result, _tx| match result {
            Ok(Some(path)) => s.export_action_file(&id, &path),
            Ok(None) => {}
            Err(_) => {
                s.actions.notice = Some("No file dialog is available on this system".to_string());
            }
        },
    );
}

// ── Templates page ─────────────────────────────────────────────────────────────────────────

fn templates_page(state: &DesktopState, theme: &PhoenixTheme, width: f32, body_h: f32) -> El {
    let mut list = col().key("actions-templates").w_full().gap(4.0);
    for (index, template) in TEMPLATES.iter().enumerate() {
        let steps = template.steps();
        list = list.child(
            row()
                .key(format!("actions-template-{index}"))
                .w_full()
                .min_h(56.0)
                .px(8.0)
                .py(8.0)
                .gap(10.0)
                .center_y()
                .radius(ui::RADIUS_CONTROL)
                .role("button")
                .label(format!("Use template {}", template.name))
                .focusable(true)
                .hover_fill(theme.hover)
                .focus_ring(2.0, 1.0, theme.selection)
                .on_press(move |s: &mut DesktopState| open_template_editor(s, index))
                .child(tile(
                    format!("actions-template-tile-{index}"),
                    action_icon(template.icon),
                    None,
                    theme,
                ))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(template.name)
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary)
                                .truncate(),
                        )
                        .child(
                            text(template.blurb)
                                .font(TYPE_META)
                                .color(theme.text_secondary)
                                .w_full()
                                .wrap(),
                        ),
                )
                .child(
                    text(step_count(steps.len()))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                ),
        );
    }
    modal_panel("actions-panel", width, theme, close_panel)
        .child(modal_header(
            "actions-header",
            "actions-close",
            &ACTIONS_GLYPH,
            "Create from Template",
            theme,
            close_panel,
        ))
        .child(
            body_scroll("actions-scroll", body_h.min(440.0))
                .px(14.0)
                .py(10.0)
                .child(list),
        )
        .child(
            col()
                .key("actions-footer")
                .w_full()
                .px(14.0)
                .py(12.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
                .child(
                    row()
                        .w_full()
                        .gap(ui::GAP_ROW)
                        .center_y()
                        .child(
                            text("Pick one to adjust it before saving.")
                                .font(TYPE_MICRO)
                                .color(theme.text_tertiary),
                        )
                        .child(el().grow(1.0))
                        .child(modal_button(
                            "actions-templates-back",
                            "Back",
                            false,
                            theme,
                            |s: &mut DesktopState, _tx: &mut Tx| {
                                s.actions.view = PanelView::List;
                            },
                        )),
                )
                .children(footer_notice(state, theme)),
        )
}

// ── Editor page ────────────────────────────────────────────────────────────────────────────

fn draft_mut(state: &mut DesktopState) -> Option<&mut EditorDraft> {
    state.actions.editor.as_mut()
}

fn step_mut(state: &mut DesktopState, index: usize) -> Option<&mut StepDraft> {
    state.actions.editor.as_mut()?.steps.get_mut(index)
}

fn editor_page(state: &DesktopState, theme: &PhoenixTheme, width: f32, body_h: f32) -> El {
    let Some(draft) = state.actions.editor.as_ref() else {
        return list_page(state, theme, width, body_h);
    };
    let title = if draft.id.is_some() {
        "Edit Action"
    } else {
        "New Action"
    };

    let name = name_field(draft, theme);

    let mut icons = row().key("actions-icons").w_full().gap(4.0).flex_wrap();
    for key in ACTION_ICON_KEYS {
        let active = draft.icon == key;
        icons = icons.child(
            el().key(format!("actions-icon-{key}"))
                .size(30.0, 30.0)
                .radius(7.0)
                .center()
                .role("button")
                .label(format!("Icon {key}"))
                .focusable(true)
                .checked(active)
                .fill(if active {
                    with_alpha(theme.accent, 0.18)
                } else {
                    theme.ctl
                })
                .hover_fill(if active {
                    with_alpha(theme.accent, 0.26)
                } else {
                    theme.ctl_strong
                })
                .border(1.0, if active { theme.accent } else { theme.border })
                .focus_ring(2.0, 1.0, theme.selection)
                .child(icon(action_icon(key), 15.0).color(if active {
                    theme.accent
                } else {
                    theme.text_secondary
                }))
                .on_press(move |s: &mut DesktopState| {
                    if let Some(d) = draft_mut(s) {
                        d.icon = key.to_string();
                    }
                }),
        );
    }

    let mut colors = row()
        .key("actions-colors")
        .w_full()
        .gap(ui::GAP_INLINE)
        .center_y();
    colors = colors.child(color_swatch(
        "actions-color-none".to_string(),
        None,
        draft.color.is_none(),
        theme,
    ));
    for (i, hex) in ACTION_COLORS.iter().enumerate() {
        colors = colors.child(color_swatch(
            format!("actions-color-{i}"),
            Some(hex),
            draft.color.as_deref() == Some(*hex),
            theme,
        ));
    }

    let mut steps = col().key("actions-steps").w_full().gap(ui::GAP_ROW);
    if draft.steps.is_empty() {
        steps = steps.child(
            text("No steps yet. Add the first one below.")
                .key("actions-steps-empty")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .py(6.0),
        );
    }
    let count = draft.steps.len();
    for (index, step) in draft.steps.iter().enumerate() {
        steps = steps.child(step_card(state, step, index, count, theme));
    }

    let mut add = row()
        .key("actions-add-step")
        .w_full()
        .gap(ui::GAP_INLINE)
        .flex_wrap();
    for kind in StepKind::ALL {
        let label = kind.label();
        add = add.child(
            el().key(format!("actions-add-{kind:?}"))
                .h(26.0)
                .px(8.0)
                .gap(5.0)
                .radius(13.0)
                .center_y()
                .role("button")
                .label(format!("Add step: {label}"))
                .focusable(true)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .focus_ring(2.0, 1.0, theme.selection)
                .child(icon(step_icon(kind), 12.0).color(theme.text_secondary))
                .child(
                    text(label)
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(theme.text_secondary),
                )
                .on_press(move |s: &mut DesktopState| {
                    if let Some(d) = draft_mut(s)
                        && d.steps.len() < crate::actions::MAX_STEPS
                    {
                        d.steps.push(StepDraft::new(kind));
                        d.error = None;
                    }
                }),
        );
    }

    let shortcut_row = shortcut_row(draft, theme);

    let mut body = col()
        .key("actions-editor-body")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .child(section_label("Name", theme))
        .child(name)
        .child(section_label("Icon", theme))
        .child(icons)
        .child(section_label("Color", theme))
        .child(colors)
        .child(section_label("Steps, run in order", theme))
        .child(steps)
        .child(section_label("Shortcut", theme))
        .child(shortcut_row);
    body = body.child(
        el().key("actions-editor-end-pad")
            .w_full()
            .h(EDITOR_END_PAD),
    );

    let mut foot = col()
        .key("actions-footer")
        .w_full()
        .px(14.0)
        .py(12.0)
        .gap(ui::GAP_ROW)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border);
    if let Some(error) = &draft.error {
        foot = foot.child(
            row()
                .key("actions-error-row")
                .w_full()
                .gap(ui::GAP_INLINE)
                .center_y()
                .child(icon(&assets::WARNING_CIRCLE, ui::ICON_INLINE).color(theme.destructive))
                .child(
                    text(error.clone())
                        .key("actions-error")
                        .font(TYPE_META)
                        .color(theme.destructive)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }
    foot = foot.child(
        row()
            .key("actions-footer-buttons")
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(modal_button(
                "actions-save",
                "Save Action",
                true,
                theme,
                |s: &mut DesktopState, _tx: &mut Tx| {
                    s.save_action_draft();
                },
            ))
            .child(el().grow(1.0))
            .child(modal_button(
                "actions-cancel",
                "Cancel",
                false,
                theme,
                |s: &mut DesktopState, _tx: &mut Tx| {
                    s.actions.view = PanelView::List;
                    s.actions.editor = None;
                },
            )),
    );

    modal_panel("actions-panel", width, theme, close_panel)
        .child(modal_header(
            "actions-header",
            "actions-close",
            &ACTIONS_GLYPH,
            title,
            theme,
            close_panel,
        ))
        .child(body_scroll("actions-scroll", (body_h - ADD_STRIP_H).max(120.0)).child(body))
        // Pinned between the scrolling body and the footer: the step chips are never a row
        // cut in half by the viewport, and adding a step never needs a scroll first.
        .child(
            col()
                .key("actions-add-strip")
                .w_full()
                .px(14.0)
                .py(8.0)
                .gap(ui::GAP_INLINE)
                .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
                .child(section_label("Add a step", theme))
                .child(add),
        )
        .child(foot)
}

/// What the pinned "Add a step" strip takes from the editor's scrolling body: its label and
/// three rows of chips at the panel's width.
const ADD_STRIP_H: f32 = 124.0;

/// The name text field, wired to the draft.
fn name_field(draft: &EditorDraft, theme: &PhoenixTheme) -> El {
    row()
        .key("actions-name-wrap")
        .w_full()
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(
            text_input(&draft.name_edit, TYPE_CONTROL)
                .key("actions-name")
                .single_line()
                .max_len(MAX_NAME_CHARS)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .autofocus()
                .label("Action name")
                .placeholder("Action name", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(|s: &mut DesktopState| match s.actions.editor.as_mut() {
                    Some(d) => &mut d.name_edit,
                    None => &mut s.actions.scratch_edit,
                })
                .on_submit(|s: &mut DesktopState, _tx| {
                    s.save_action_draft();
                }),
        )
}

fn color_swatch(key: String, hex: Option<&&str>, active: bool, theme: &PhoenixTheme) -> El {
    let owned: Option<String> = hex.map(|h| (*h).to_string());
    let fill = owned.as_deref().map_or(theme.ctl_strong, hex_color);
    let value = owned.clone();
    el().key(key)
        .size(22.0, 22.0)
        .radius(11.0)
        .center()
        .role("button")
        .label(match &owned {
            Some(h) => format!("Colour {h}"),
            None => "No colour".to_string(),
        })
        .focusable(true)
        .checked(active)
        .fill(fill)
        .border(
            2.0,
            if active {
                theme.text_primary
            } else {
                Color::TRANSPARENT
            },
        )
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(move |s: &mut DesktopState| {
            if let Some(d) = draft_mut(s) {
                d.color = value.clone();
            }
        })
}

fn shortcut_row(draft: &EditorDraft, theme: &PhoenixTheme) -> El {
    let label = if draft.capturing_shortcut {
        "Press the keys… (Esc cancels)".to_string()
    } else {
        draft
            .shortcut
            .as_ref()
            .map_or_else(|| "None".to_string(), KeyChord::display_label)
    };
    row()
        .key("actions-shortcut-row")
        .w_full()
        .gap(ui::GAP_ROW)
        .center_y()
        .child(
            el().key("actions-shortcut-record")
                .h(28.0)
                .px(12.0)
                .radius(5.0)
                .center()
                .role("button")
                .label("Record shortcut")
                .focusable(true)
                .fill(if draft.capturing_shortcut {
                    with_alpha(theme.accent, 0.18)
                } else {
                    theme.ctl
                })
                .hover_fill(theme.ctl_strong)
                .border(
                    1.0,
                    if draft.capturing_shortcut {
                        theme.accent
                    } else {
                        theme.border
                    },
                )
                .focus_ring(2.0, 1.0, theme.selection)
                .child(
                    text(label)
                        .key("actions-shortcut-label")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(theme.text_primary),
                )
                .on_press(|s: &mut DesktopState| {
                    if let Some(d) = draft_mut(s) {
                        d.capturing_shortcut = !d.capturing_shortcut;
                    }
                }),
        )
        .child(chip(
            "actions-shortcut-clear".to_string(),
            "Clear",
            false,
            theme,
            |s: &mut DesktopState| {
                if let Some(d) = draft_mut(s) {
                    d.shortcut = None;
                    d.capturing_shortcut = false;
                }
            },
        ))
        .child(
            text("Runs the action on the selection from anywhere. Needs Ctrl or Alt.")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        )
}

fn step_card(
    state: &DesktopState,
    step: &StepDraft,
    index: usize,
    count: usize,
    theme: &PhoenixTheme,
) -> El {
    let hover = state.actions.drop_hover == Some(index);
    let kind = step.kind;
    let label = kind.label();
    let grip = el()
        .key(format!("actions-step-grip-{index}"))
        .size(22.0, 26.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(format!("Drag step {} to reorder", index + 1))
        .help("Drag to reorder")
        .hover_fill(theme.hover)
        .child(icon(&GRIP_GLYPH, ui::ICON_INLINE).color(theme.text_tertiary))
        .on_drag_payload(move |_s: &DesktopState| Some(DragPayload::new(StepDrag(index))))
        .drag_preview_label(format!("{}. {label}", index + 1));

    let header = row()
        .key(format!("actions-step-head-{index}"))
        .w_full()
        .gap(ui::GAP_ROW)
        .center_y()
        .child(grip)
        .child(
            el().size(20.0, 20.0)
                .radius(10.0)
                .center()
                .fill(theme.ctl_strong)
                .child(
                    text((index + 1).to_string())
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                ),
        )
        .child(icon(step_icon(kind), ui::ICON_INLINE).color(theme.accent))
        .child(
            text(label)
                .key(format!("actions-step-title-{index}"))
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(
            ghost_icon_button(
                format!("actions-step-up-{index}"),
                &assets::CARET_UP,
                "Move step up",
                theme,
                move |s, _tx| move_step(s, index, index.wrapping_sub(1)),
            )
            .opacity(if index == 0 { 0.35 } else { 1.0 }),
        )
        .child(
            ghost_icon_button(
                format!("actions-step-down-{index}"),
                &assets::CARET_DOWN,
                "Move step down",
                theme,
                move |s, _tx| move_step(s, index, index + 1),
            )
            .opacity(if index + 1 >= count { 0.35 } else { 1.0 }),
        )
        .child(ghost_icon_button(
            format!("actions-step-remove-{index}"),
            &assets::X_MARK,
            "Remove step",
            theme,
            move |s, _tx| {
                if let Some(d) = draft_mut(s)
                    && index < d.steps.len()
                {
                    d.steps.remove(index);
                    d.error = None;
                }
            },
        ));

    let mut card = col()
        .key(format!("actions-step-{index}"))
        .w_full()
        .padding(10.0)
        .gap(ui::GAP_ROW)
        .radius(ui::RADIUS_CONTROL)
        .fill(theme.card)
        .border(1.0, if hover { theme.accent } else { theme.border })
        .child(header)
        .on_payload_hover(
            move |s: &mut DesktopState, hover, _tx| match hover.phase() {
                PayloadHoverPhase::Leave => {
                    if s.actions.drop_hover == Some(index) {
                        s.actions.drop_hover = None;
                    }
                }
                _ => s.actions.drop_hover = Some(index),
            },
        )
        .on_payload_drop_as(move |s: &mut DesktopState, drag: &StepDrag, _pt, _tx| {
            s.actions.drop_hover = None;
            move_step(s, drag.0, index);
        });
    if let Some(params) = step_params(state, step, index, theme) {
        card = card.child(params);
    }
    card.child(
        text(kind.hint())
            .key(format!("actions-step-hint-{index}"))
            .font(TYPE_MICRO)
            .color(theme.text_tertiary)
            .w_full()
            .wrap(),
    )
}

/// Moves step `from` to position `to` (both in range), keeping the others in order.
pub fn move_step(state: &mut DesktopState, from: usize, to: usize) {
    let Some(draft) = draft_mut(state) else {
        return;
    };
    if from >= draft.steps.len() || to >= draft.steps.len() || from == to {
        return;
    }
    let step = draft.steps.remove(from);
    draft.steps.insert(to, step);
}

fn step_text_field(
    index: usize,
    edit: &TextEdit,
    placeholder: &'static str,
    label: &'static str,
    max_len: usize,
    theme: &PhoenixTheme,
) -> El {
    row()
        .key(format!("actions-step-field-wrap-{index}"))
        .w_full()
        .h(30.0)
        .px(10.0)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(
            text_input(edit, TYPE_CONTROL)
                .key(format!("actions-step-field-{index}"))
                .single_line()
                .max_len(max_len)
                .h(22.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .label(format!("{label}, step {}", index + 1))
                .placeholder(placeholder, theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(move |s: &mut DesktopState| {
                    // A draft that vanished between frames edits a scratch field instead.
                    if s.actions
                        .editor
                        .as_ref()
                        .is_some_and(|d| index < d.steps.len())
                    {
                        match s
                            .actions
                            .editor
                            .as_mut()
                            .and_then(|d| d.steps.get_mut(index))
                        {
                            Some(step) => &mut step.text_edit,
                            None => &mut s.actions.scratch_edit,
                        }
                    } else {
                        &mut s.actions.scratch_edit
                    }
                }),
        )
}

fn step_params(
    state: &DesktopState,
    step: &StepDraft,
    index: usize,
    theme: &PhoenixTheme,
) -> Option<El> {
    match step.kind {
        StepKind::AddTags | StepKind::RemoveTags => Some(step_text_field(
            index,
            &step.text_edit,
            "cat, landscape, to-edit",
            "Tags",
            MAX_TAGS_LEN,
            theme,
        )),
        StepKind::SetAnnotation => Some(step_text_field(
            index,
            &step.text_edit,
            "Note text (empty clears the note)",
            "Note",
            crate::actions::MAX_TEXT_CHARS,
            theme,
        )),
        StepKind::SetUrl => Some(step_text_field(
            index,
            &step.text_edit,
            "https://… (empty clears the URL)",
            "Source URL",
            crate::actions::MAX_TEXT_CHARS,
            theme,
        )),
        StepKind::Rename => {
            let example = expand_rename_pattern(
                &step.text_edit.text,
                "Sunset",
                "jpg",
                1,
                1_733_000_000_000,
                42,
            );
            Some(
                col()
                    .key(format!("actions-step-rename-{index}"))
                    .w_full()
                    .gap(ui::GAP_INLINE)
                    .child(step_text_field(
                        index,
                        &step.text_edit,
                        "{n:3} {name}",
                        "Rename pattern",
                        200,
                        theme,
                    ))
                    .child(
                        text(if example.is_empty() {
                            "Example: (enter a pattern)".to_string()
                        } else {
                            format!("Example for “Sunset”: {example}")
                        })
                        .key(format!("actions-step-example-{index}"))
                        .font(TYPE_META)
                        .color(theme.text_secondary),
                    ),
            )
        }
        StepKind::SetRating => {
            let mut stars = row()
                .key(format!("actions-step-stars-{index}"))
                .gap(4.0)
                .center_y();
            for value in 1..=5u8 {
                let on = value <= step.rating;
                stars = stars.child(
                    el().key(format!("actions-step-star-{index}-{value}"))
                        .size(26.0, 26.0)
                        .radius(5.0)
                        .center()
                        .role("button")
                        .label(format!("{value} stars"))
                        .focusable(true)
                        .hover_fill(theme.hover)
                        .focus_ring(2.0, 1.0, theme.selection)
                        .child(
                            icon(
                                if on {
                                    &assets::STAR_FILLED
                                } else {
                                    &assets::STAR_OUTLINE
                                },
                                16.0,
                            )
                            .color(if on {
                                theme.star
                            } else {
                                theme.text_tertiary
                            }),
                        )
                        .on_press(move |s: &mut DesktopState| {
                            if let Some(st) = step_mut(s, index) {
                                st.rating = value;
                            }
                        }),
                );
            }
            Some(stars)
        }
        StepKind::SetFavourite | StepKind::SetSeen => {
            let (on, off) = if step.kind == StepKind::SetFavourite {
                ("Favorite", "Not favorite")
            } else {
                ("Seen", "Unseen")
            };
            Some(
                row()
                    .key(format!("actions-step-flag-{index}"))
                    .gap(ui::GAP_INLINE)
                    .child(chip(
                        format!("actions-step-flag-on-{index}"),
                        on,
                        step.flag,
                        theme,
                        move |s: &mut DesktopState| {
                            if let Some(st) = step_mut(s, index) {
                                st.flag = true;
                            }
                        },
                    ))
                    .child(chip(
                        format!("actions-step-flag-off-{index}"),
                        off,
                        !step.flag,
                        theme,
                        move |s: &mut DesktopState| {
                            if let Some(st) = step_mut(s, index) {
                                st.flag = false;
                            }
                        },
                    )),
            )
        }
        StepKind::AddToFolder | StepKind::MoveToFolder | StepKind::RemoveFromFolder => {
            Some(folder_picker(state, step, index, theme))
        }
        StepKind::RunPlugin => Some(plugin_picker(state, step, index, theme)),
        StepKind::ClearRating | StepKind::MoveToTrash => None,
    }
}

/// Longest tag list a step field accepts.
const MAX_TAGS_LEN: usize = 600;

fn folder_rows(state: &DesktopState, query: &str) -> Rc<Vec<PickRow>> {
    let revision = state.folder_data_revision;
    if let Some((q, rev, rows)) = state.actions.folder_pick_cache.borrow().as_ref()
        && q == query
        && *rev == revision
    {
        return Rc::clone(rows);
    }
    let rows = Rc::new(state.folder_matches(query, &HashSet::new(), FOLDER_PICK_ROWS));
    *state.actions.folder_pick_cache.borrow_mut() =
        Some((query.to_string(), revision, Rc::clone(&rows)));
    rows
}

fn folder_picker(state: &DesktopState, step: &StepDraft, index: usize, theme: &PhoenixTheme) -> El {
    if !step.folder.name.is_empty() {
        let shown = step.folder.display();
        return row()
            .key(format!("actions-step-folder-{index}"))
            .w_full()
            .h(30.0)
            .px(10.0)
            .gap(ui::GAP_ROW)
            .center_y()
            .radius(ui::RADIUS_SMALL)
            .fill(theme.surface)
            .border(1.0, theme.border)
            .child(icon(&assets::FOLDER_SIMPLE, ui::ICON_INLINE).color(theme.accent))
            .child(
                text(shown)
                    .key(format!("actions-step-folder-name-{index}"))
                    .font(TYPE_META_MEDIUM)
                    .color(theme.text_primary)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(chip(
                format!("actions-step-folder-change-{index}"),
                "Change",
                false,
                theme,
                move |s: &mut DesktopState| {
                    if let Some(st) = step_mut(s, index) {
                        st.folder = crate::actions::FolderRef::default();
                        st.folder_edit = TextEdit::default();
                    }
                },
            ));
    }
    let rows = folder_rows(state, &step.folder_edit.text);
    let mut list = col()
        .key(format!("actions-step-picks-{index}"))
        .w_full()
        .gap(2.0);
    if rows.is_empty() {
        list = list.child(
            text("No folder matches")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .px(8.0)
                .py(4.0),
        );
    }
    for (n, data) in rows.iter().enumerate() {
        let PickTarget::Folder(folder_id) = data.target else {
            continue;
        };
        list = list.child(
            row()
                .key(format!("actions-step-pick-{index}-{n}"))
                .w_full()
                .h(34.0)
                .px(8.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .role("button")
                .label(format!("{} {}", data.title, data.subtitle))
                .focusable(true)
                .hover_fill(theme.hover)
                .focus_ring(2.0, 1.0, theme.selection)
                .on_press(move |s: &mut DesktopState| {
                    let reference = crate::actions::FolderRef::to_folder(s, folder_id);
                    if let Some(st) = step_mut(s, index) {
                        st.folder = reference;
                    }
                    if let Some(d) = draft_mut(s) {
                        d.error = None;
                    }
                })
                .child(icon(&assets::FOLDER_SIMPLE, ui::ICON_INLINE).color(theme.text_tertiary))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(
                            text(data.title.clone())
                                .font(TYPE_META_MEDIUM)
                                .color(theme.text_primary)
                                .truncate(),
                        )
                        .child(
                            text(data.subtitle.clone())
                                .font(TYPE_MICRO)
                                .color(theme.text_tertiary)
                                .truncate(),
                        ),
                ),
        );
    }
    col()
        .key(format!("actions-step-folderpick-{index}"))
        .w_full()
        .gap(ui::GAP_INLINE)
        .child(
            row()
                .key(format!("actions-step-field-wrap-{index}"))
                .w_full()
                .h(30.0)
                .px(10.0)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(
                    text_input(&step.folder_edit, TYPE_CONTROL)
                        .key(format!("actions-step-folder-input-{index}"))
                        .single_line()
                        .max_len(80)
                        .h(22.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .align_y(Align::Center)
                        .fill(Color::TRANSPARENT)
                        .focusable(true)
                        .label(format!("Find a folder, step {}", index + 1))
                        .placeholder("Find a folder…", theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .selection_color(with_alpha(theme.accent, 0.25))
                        .on_edit(move |s: &mut DesktopState| {
                            let ok = s
                                .actions
                                .editor
                                .as_ref()
                                .is_some_and(|d| index < d.steps.len());
                            if ok {
                                match s
                                    .actions
                                    .editor
                                    .as_mut()
                                    .and_then(|d| d.steps.get_mut(index))
                                {
                                    Some(step) => &mut step.folder_edit,
                                    None => &mut s.actions.scratch_edit,
                                }
                            } else {
                                &mut s.actions.scratch_edit
                            }
                        }),
                ),
        )
        .child(list)
}

fn plugin_picker(state: &DesktopState, step: &StepDraft, index: usize, theme: &PhoenixTheme) -> El {
    let mut options = Vec::new();
    for plugin in crate::plugins::discover_plugins().iter() {
        if !crate::plugins::enabled(state, plugin) {
            continue;
        }
        for act in &plugin.actions {
            // WASM / command hooks finish in the background, out of order: not steps.
            if crate::plugins::plugin_action_runs_inline(&plugin.id, &act.id).is_err() {
                continue;
            }
            options.push((
                plugin.id.clone(),
                plugin.name.clone(),
                act.id.clone(),
                act.label.clone(),
            ));
        }
    }
    let mut box_ = col()
        .key(format!("actions-step-plugins-{index}"))
        .w_full()
        .gap(4.0);
    if options.is_empty() {
        return box_.child(
            text("No enabled plugin has a built-in action to run here (WASM and command plugins run in the background, so they cannot be a step). Enable one under Settings, Plugins.")
                .key(format!("actions-step-plugins-empty-{index}"))
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        );
    }
    for (n, (plugin_id, plugin_name, action_id, action_label)) in
        options.into_iter().enumerate().take(12)
    {
        let active = step.plugin_id == plugin_id && step.action_id == action_id;
        let (pid, aid) = (plugin_id.clone(), action_id.clone());
        box_ = box_.child(
            row()
                .key(format!("actions-step-plugin-{index}-{n}"))
                .w_full()
                .h(30.0)
                .px(8.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .role("button")
                .label(format!("{plugin_name}: {action_label}"))
                .focusable(true)
                .checked(active)
                .fill(if active {
                    with_alpha(theme.accent, 0.16)
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(theme.hover)
                .focus_ring(2.0, 1.0, theme.selection)
                .on_press(move |s: &mut DesktopState| {
                    if let Some(st) = step_mut(s, index) {
                        st.plugin_id = pid.clone();
                        st.action_id = aid.clone();
                    }
                })
                .child(icon(&assets::PUZZLE, ui::ICON_INLINE).color(theme.text_tertiary))
                .child(
                    text(format!("{plugin_name} · {action_label}"))
                        .font(TYPE_META_MEDIUM)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    box_
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    use crate::actions::{ActionDef, ActionStep, FolderRef};

    fn rt(state: DesktopState) -> Runtime<DesktopState> {
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::for_mode(s.dark);
                col()
                    .w_full()
                    .h_full()
                    .fill(theme.bg)
                    .child(actions_panel_view(s, &theme, cx))
            },
            (900.0, 1100.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.016);
        rt
    }

    fn rect_of(rt: &Runtime<DesktopState>, key: &str) -> Option<[f32; 4]> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .map(|e| e.rect)
    }

    fn live(rt: &Runtime<DesktopState>, key: &str) -> bool {
        rect_of(rt, key).is_some()
    }

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let [x, y, w, h] = rect_of(rt, key).unwrap_or_else(|| panic!("no element {key}"));
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        rt.pointer_move(cx, cy);
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        for _ in 0..4 {
            rt.frame(0.05);
        }
    }

    fn open(state: &mut DesktopState) {
        state.actions.loaded_generation = Some(state.actions.library_epoch);
        state.actions.open = true;
    }

    fn sample() -> ActionDef {
        let mut def = ActionDef::new(
            "Tag and rate",
            vec![
                ActionStep::AddTags {
                    tags: vec!["cat".into()],
                },
                ActionStep::SetRating { rating: 4 },
            ],
        );
        def.id = "act-1".into();
        def
    }

    #[test]
    fn an_empty_library_shows_the_explaining_empty_state_and_the_three_footer_buttons() {
        let mut state = DesktopState::default();
        open(&mut state);
        let rt = rt(state);
        for key in [
            "actions-panel",
            "actions-empty",
            "actions-empty-body",
            "actions-search",
            "actions-new",
            "actions-from-template",
            "actions-import",
        ] {
            assert!(live(&rt, key), "{key} renders");
        }
    }

    #[test]
    fn saved_actions_list_with_run_and_row_controls_and_search_filters_them() {
        let mut state = DesktopState::default();
        open(&mut state);
        state.actions.list = vec![sample()];
        let mut rt = rt(state);
        for key in [
            "actions-row-act-1",
            "actions-row-run-act-1",
            "actions-row-edit-act-1",
            "actions-row-duplicate-act-1",
            "actions-row-export-act-1",
            "actions-row-delete-act-1",
        ] {
            assert!(live(&rt, key), "{key} renders");
        }
        assert!(!live(&rt, "actions-empty"));
        rt.state.actions.search_edit = TextEdit::new("zzz");
        rt.invalidate();
        for _ in 0..4 {
            rt.frame(0.1);
        }
        assert!(live(&rt, "actions-no-match") && !live(&rt, "actions-row-act-1"));
        rt.state.actions.search_edit = TextEdit::new("rate");
        rt.invalidate();
        for _ in 0..4 {
            rt.frame(0.1);
        }
        assert!(
            live(&rt, "actions-row-act-1"),
            "the search also reads the steps"
        );
    }

    #[test]
    fn run_without_a_selection_says_so_and_with_one_applies_the_steps_as_one_undo() {
        let mut state = crate::demo_state(true, crate::state::ActiveView::SetDetail);
        open(&mut state);
        state.actions.list = vec![sample()];
        let mut rt = rt(state);
        rt.state.multi_selection.clear();
        rt.state.selected_item = None;
        click(&mut rt, "actions-row-run-act-1");
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .contains("Select items")
        );
        assert!(
            rt.state.actions.open,
            "the panel stays so a selection can follow"
        );

        rt.state.status_toast = None;
        rt.state.selected_item = Some(phoenix_core::ItemId(1));
        let before = rt.state.undo.undo_len();
        click(&mut rt, "actions-row-run-act-1");
        assert!(
            !rt.state.actions.open,
            "the panel closes while the action runs"
        );
        assert_eq!(
            rt.state.undo.undo_len(),
            before + 1,
            "ONE undo step for both steps"
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .contains("Tag and rate")
        );
        assert!(
            rt.state
                .undo
                .next_undo_label()
                .unwrap_or("")
                .contains("Tag and rate")
        );
    }

    #[test]
    fn delete_asks_twice_and_keep_cancels() {
        let mut state = DesktopState::default();
        open(&mut state);
        state.actions.list = vec![sample()];
        let mut rt = rt(state);
        click(&mut rt, "actions-row-delete-act-1");
        assert!(live(&rt, "actions-row-confirm-act-1"));
        click(&mut rt, "actions-row-keep-act-1");
        assert_eq!(rt.state.actions.list.len(), 1);
        click(&mut rt, "actions-row-delete-act-1");
        click(&mut rt, "actions-row-confirm-act-1");
        assert!(rt.state.actions.list.is_empty());
    }

    #[test]
    fn the_editor_builds_saves_validates_and_reorders_steps() {
        let mut state = DesktopState::default();
        open(&mut state);
        let mut rt = rt(state);
        click(&mut rt, "actions-new");
        assert_eq!(rt.state.actions.view, PanelView::Editor);
        for key in [
            "actions-name",
            "actions-save",
            "actions-cancel",
            "actions-add-AddTags",
            "actions-shortcut-record",
        ] {
            assert!(live(&rt, key), "{key} renders");
        }
        // Saving an empty draft explains what is missing.
        click(&mut rt, "actions-save");
        assert_eq!(
            rt.state
                .actions
                .editor
                .as_ref()
                .and_then(|d| d.error.clone())
                .as_deref(),
            Some("Give the action a name")
        );
        rt.state.actions.editor.as_mut().unwrap().name_edit = TextEdit::new("Mine");
        click(&mut rt, "actions-save");
        assert_eq!(
            rt.state
                .actions
                .editor
                .as_ref()
                .and_then(|d| d.error.clone())
                .as_deref(),
            Some("Add at least one step")
        );
        click(&mut rt, "actions-add-AddTags");
        click(&mut rt, "actions-add-SetRating");
        click(&mut rt, "actions-add-MoveToTrash");
        assert_eq!(rt.state.actions.editor.as_ref().unwrap().steps.len(), 3);
        assert!(live(&rt, "actions-step-2") && live(&rt, "actions-step-field-0"));
        // Reorder: the trash step up, then remove the tag step.
        click(&mut rt, "actions-step-up-2");
        assert_eq!(
            rt.state.actions.editor.as_ref().unwrap().steps[1].kind,
            StepKind::MoveToTrash
        );
        click(&mut rt, "actions-step-remove-0");
        assert_eq!(rt.state.actions.editor.as_ref().unwrap().steps.len(), 2);
        click(&mut rt, "actions-step-star-1-3");
        // The rating step is now second (after the trash step moved to the front).
        let steps = &rt.state.actions.editor.as_ref().unwrap().steps;
        assert_eq!(
            (steps[0].kind, steps[1].kind),
            (StepKind::MoveToTrash, StepKind::SetRating)
        );
        click(&mut rt, "actions-save");
        assert_eq!(rt.state.actions.view, PanelView::List);
        assert_eq!(rt.state.actions.list.len(), 1);
        let saved = &rt.state.actions.list[0];
        assert_eq!(saved.name, "Mine");
        assert_eq!(
            saved.steps,
            vec![ActionStep::MoveToTrash, ActionStep::SetRating { rating: 3 }]
        );
    }

    #[test]
    fn move_step_reorders_in_place_and_ignores_bad_indexes() {
        let mut s = DesktopState::default();
        let mut draft = EditorDraft::new_blank();
        for kind in [
            StepKind::AddTags,
            StepKind::SetRating,
            StepKind::MoveToTrash,
        ] {
            draft.steps.push(StepDraft::new(kind));
        }
        s.actions.editor = Some(draft);
        let kinds = |s: &DesktopState| -> Vec<StepKind> {
            s.actions
                .editor
                .as_ref()
                .unwrap()
                .steps
                .iter()
                .map(|d| d.kind)
                .collect()
        };
        move_step(&mut s, 0, 2);
        assert_eq!(
            kinds(&s),
            [
                StepKind::SetRating,
                StepKind::MoveToTrash,
                StepKind::AddTags
            ]
        );
        move_step(&mut s, 2, 0);
        assert_eq!(
            kinds(&s),
            [
                StepKind::AddTags,
                StepKind::SetRating,
                StepKind::MoveToTrash
            ]
        );
        move_step(&mut s, 1, 9);
        move_step(&mut s, 9, 0);
        move_step(&mut s, 1, 1);
        assert_eq!(
            kinds(&s),
            [
                StepKind::AddTags,
                StepKind::SetRating,
                StepKind::MoveToTrash
            ]
        );
    }

    #[test]
    fn a_template_opens_the_editor_prefilled_and_needs_its_folder_before_saving() {
        let mut state = DesktopState::default();
        open(&mut state);
        let mut rt = rt(state);
        click(&mut rt, "actions-from-template");
        assert_eq!(rt.state.actions.view, PanelView::Templates);
        assert!(live(&rt, "actions-template-0") && live(&rt, "actions-templates-back"));
        let folder_template = TEMPLATES
            .iter()
            .position(|t| t.name == "File into a folder")
            .unwrap();
        click(&mut rt, &format!("actions-template-{folder_template}"));
        assert_eq!(rt.state.actions.view, PanelView::Editor);
        let draft = rt.state.actions.editor.as_ref().unwrap();
        assert_eq!(draft.name_edit.text, "File into a folder");
        assert_eq!(draft.steps.len(), 2);
        assert!(draft.id.is_none(), "a template starts a new action");
        click(&mut rt, "actions-save");
        assert_eq!(
            rt.state
                .actions
                .editor
                .as_ref()
                .and_then(|d| d.error.clone())
                .as_deref(),
            Some("Step 1: Choose a folder")
        );
        assert!(rt.state.actions.list.is_empty());
    }

    #[test]
    fn escape_steps_back_from_the_editor_then_closes_the_panel() {
        let mut state = DesktopState::default();
        open(&mut state);
        let mut rt = rt(state);
        click(&mut rt, "actions-new");
        close_panel(&mut rt.state);
        assert_eq!(rt.state.actions.view, PanelView::List);
        assert!(rt.state.actions.open);
        close_panel(&mut rt.state);
        assert!(!rt.state.actions.open);
    }

    #[test]
    fn recording_a_shortcut_validates_and_the_shortcut_runs_the_action() {
        let mut state = DesktopState::default();
        open(&mut state);
        state.actions.list = vec![sample()];
        let ctrl_1 = KeyEvent {
            key: Key::Text("1".into()),
            mods: rune::Mods {
                ctrl: true,
                ..rune::Mods::default()
            },
        };
        let plain_1 = KeyEvent {
            key: Key::Text("1".into()),
            mods: rune::Mods::default(),
        };
        let ctrl_k = KeyEvent {
            key: Key::Text("k".into()),
            mods: rune::Mods {
                ctrl: true,
                ..rune::Mods::default()
            },
        };
        open_edit_editor(&mut state, "act-1");
        state.actions.editor.as_mut().unwrap().capturing_shortcut = true;
        assert!(capture_shortcut_key(&mut state, &plain_1));
        assert!(
            state
                .actions
                .editor
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("Ctrl or Alt"),
            "a bare key is refused"
        );
        state.actions.editor.as_mut().unwrap().capturing_shortcut = true;
        assert!(capture_shortcut_key(&mut state, &ctrl_k));
        assert!(
            state
                .actions
                .editor
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("already"),
            "a built-in shortcut is refused"
        );
        state.actions.editor.as_mut().unwrap().capturing_shortcut = true;
        assert!(capture_shortcut_key(&mut state, &ctrl_1));
        assert_eq!(
            state.actions.editor.as_ref().unwrap().shortcut,
            Some(KeyChord::ctrl("1"))
        );
        assert!(state.save_action_draft());
        assert_eq!(state.action_for_shortcut(&ctrl_1).as_deref(), Some("act-1"));
        // Nothing selected: the shortcut still consumes the key and explains itself.
        state.status_toast = None;
        assert!(run_shortcut_key(&mut state, &ctrl_1));
        assert!(
            state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .contains("Select items")
        );
        assert!(!run_shortcut_key(&mut state, &plain_1));
        // Another action may not take the same chord.
        assert!(
            state
                .check_action_shortcut(&KeyChord::ctrl("1"), Some("other"))
                .is_err()
        );
        assert!(
            state
                .check_action_shortcut(&KeyChord::ctrl("1"), Some("act-1"))
                .is_ok()
        );
    }

    #[test]
    fn folder_refs_and_step_summaries_read_naturally() {
        assert_eq!(ActionStep::SetRating { rating: 3 }.summary(), "Rating 3");
        let f = FolderRef {
            id: None,
            name: "Kyoto".into(),
            path: "Trips".into(),
        };
        assert_eq!(f.display(), "Trips / Kyoto");
    }
}
