//! Built-in AI assistant split pane (propose/apply/undo ChangeSet UX per D12).
//!
//! Apply and Undo run every [`ChangeOp`] through the op log on the open library
//! ([`crate::library::LiveLibrary::apply_change_set`]): one transaction each, so a proposal is
//! marked Applied (or Undone) only once all its ops were written, never when Read-Only Mode,
//! a running Action, a missing library or a failing op stopped it. Revert and Delete on a
//! message take a second click to confirm; a deleted thread comes back from the toast's Undo.
//!
//! Docked flush against the window's right edge like the inspector, never a floating mobile
//! drawer: a 40 pt toolbar header on the global top hairline, a dense 12 pt message feed with a
//! structured ChangeSet diff table, a compact quick-action strip and a docked prompt composer
//! sitting on the pane's bottom hairline.

use std::collections::HashSet;

use phoenix_core::{ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId, TagId};
use rune::{
    Align, Color, Cursor, Cx, El, ScrollSpec, TextEdit, Tx, col, el, icon, row, text, text_input,
};

use crate::assets;
use crate::panel_dock::{DockHeader, DockPanel};
use crate::state::{
    AssistantConfirm, AssistantMessage, AssistantThread, DeletedAssistantThread, DesktopState,
    ToastUndo,
};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, STATUS_BAR_HEIGHT, TOOLBAR_HEIGHT, TYPE_BODY_SEMIBOLD, TYPE_CONTROL,
    TYPE_CONTROL_MEDIUM, TYPE_META, TYPE_META_SEMIBOLD, TYPE_MICRO, TYPE_MICRO_CONTROL,
    TYPE_MICRO_SEMIBOLD, rgba,
};

/// Fixed pane width in points (D12). Widened to 320 pt to match the upgraded Inspector rail.
pub(crate) const DRAWER_WIDTH: f32 = 320.0;
/// Horizontal inset of the pane's header, transcript and card content.
const DRAWER_PADDING: f32 = 12.0;
/// Width available to transcript messages, cards and chips inside the pane (264pt).
const CONTENT_WIDTH: f32 = DRAWER_WIDTH - 2.0 * DRAWER_PADDING;
/// Inset of a ChangeSet card's content inside the pane's content column.
const CARD_PADDING: f32 = 10.0;
/// Header row height, matching the main toolbar so both share the global top hairline.
const HEADER_HEIGHT: f32 = TOOLBAR_HEIGHT;
/// Vertical padding of the docked quick-action strip.
const FOOTER_PADDING: f32 = 8.0;
/// Height of the docked prompt composer, matching `STATUS_BAR_HEIGHT` so the bottom hairline
/// runs continuously across sidebar, main canvas and assistant pane.
const COMPOSER_HEIGHT: f32 = STATUS_BAR_HEIGHT;
/// Placeholder shown in the composer while no prompt is staged.
/// Height of the composer's recessed prompt field (border box).
const COMPOSER_FIELD_HEIGHT: f32 = 26.0;
/// Longest accepted prompt.
const PROMPT_MAX_LEN: usize = 500;
const PROMPT_PLACEHOLDER: &str = "Ask Suzaku to find, tag, or rate items…";
/// Hint shown in an empty transcript.
const EMPTY_HINT: &str = "Ask Suzaku to find, summarize, or rate items in your library.";

/// Quick-action chips `(label, staged prompt)`. They are format-agnostic library actions that
/// work on photos, videos, PDFs and anything else Suzaku indexes.
const SUGGESTIONS: &[(&str, &str)] = &[
    ("Find untagged items", "Find untagged items"),
    ("Summarize library formats", "Summarize library formats"),
    ("Rate selected 4★", "Rate selected items 4★"),
    ("Find duplicates", "Find duplicate files"),
];

#[cfg(test)]
pub fn assistant_view(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    let trailing = cx.chrome_insets().trailing.max(0.0);
    assistant_in_stage_with_insets(
        state,
        theme,
        cx,
        state.assistant_width,
        cx.window_size().1,
        DockHeader::new(0.0, trailing),
    )
}

pub(crate) fn assistant_in_stage_with_insets(
    state: &DesktopState,
    theme: &PhoenixTheme,
    _cx: &mut Cx<DesktopState>,
    width: f32,
    height: f32,
    dock: DockHeader,
) -> El {
    let can_undo = !state.applied_history.is_empty();
    let mut pane = col()
        .key("assistant")
        .w(width)
        .h_full()
        .min_h(0.0)
        .fill(theme.sidebar)
        // Full-height split pane: one crisp hairline on the left, no radius, shadow or inset.
        .border_sides([0.0, 0.0, 0.0, 1.0], theme.border)
        .child(header(theme, can_undo, dock))
        .child(thread_toolbar(state, theme, can_undo, dock));
    // In a shared rail keep the composer fixed. The thread picker can fill the
    // conversation area and suggestions scroll with the messages.
    if height < 440.0 {
        let body = if state.assistant_threads_open {
            threads_panel(state, theme)
                .grow(1.0)
                .min_h(0.0)
                .max_h(height)
        } else {
            transcript(state, theme).child(suggestion_row(theme))
        };
        return pane.child(body).child(composer(state, theme));
    }
    if state.assistant_threads_open {
        pane = pane.child(threads_panel(state, theme));
    }
    pane.child(transcript(state, theme))
        .child(footer(state, theme))
}

/// Syncs `state.assistant_messages` / `state.applied_history` into the currently active thread
/// slot before switching, forking, or creating a new thread. The transcript may have changed,
/// so an armed Revert / Delete confirmation is dropped: its index may now name another message.
pub(crate) fn sync_active_thread(s: &mut DesktopState) {
    disarm(s);
    if s.assistant_threads.is_empty() {
        s.assistant_threads.push(AssistantThread {
            id: "thread-1".to_string(),
            title: "New Chat".to_string(),
            messages: Vec::new(),
            applied_history: Vec::new(),
        });
        s.active_assistant_thread = 0;
    }
    let idx = s.active_assistant_thread.min(s.assistant_threads.len() - 1);
    s.active_assistant_thread = idx;
    let thread = &mut s.assistant_threads[idx];
    thread.messages = s.assistant_messages.clone();
    thread.applied_history = s.applied_history.clone();
    if thread.title == "New Chat"
        && let Some(first_user) = thread.messages.iter().find(|m| m.role == "user")
    {
        let short: String = first_user.content.chars().take(28).collect();
        if !short.is_empty() {
            thread.title = short;
        }
    }
}

fn load_thread(s: &mut DesktopState, idx: usize) {
    s.abandon_assistant_turn();
    sync_active_thread(s);
    if let Some(target) = s.assistant_threads.get(idx).cloned() {
        s.active_assistant_thread = idx;
        s.assistant_messages = target.messages;
        s.applied_history = target.applied_history;
        s.assistant_editing_index = None;
        s.assistant_renaming_thread = false;
        s.assistant_threads_open = false;
    }
}

/// A thread id no thread uses: `thread-{n}` one past the highest `n` in the list and in the
/// deleted thread the toast's Undo may restore. (Counting the threads repeats an id once one
/// was deleted and restored.)
fn next_thread_id(s: &DesktopState) -> String {
    let highest = s
        .assistant_threads
        .iter()
        .chain(s.assistant_deleted_thread.as_ref().map(|d| &d.thread))
        .filter_map(|t| t.id.strip_prefix("thread-")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    format!("thread-{}", highest + 1)
}

fn create_new_thread(s: &mut DesktopState) {
    s.abandon_assistant_turn();
    sync_active_thread(s);
    let id = next_thread_id(s);
    s.assistant_threads.push(AssistantThread {
        id,
        title: "New Chat".to_string(),
        messages: Vec::new(),
        applied_history: Vec::new(),
    });
    let idx = s.assistant_threads.len() - 1;
    s.active_assistant_thread = idx;
    s.assistant_messages.clear();
    s.applied_history.clear();
    s.assistant_editing_index = None;
    s.assistant_renaming_thread = false;
    s.assistant_threads_open = false;
}

fn fork_thread_at(s: &mut DesktopState, index: usize) {
    s.abandon_assistant_turn();
    sync_active_thread(s);
    let end = (index + 1).min(s.assistant_messages.len());
    let forked_messages = s.assistant_messages[..end].to_vec();
    let base_title = s
        .assistant_threads
        .get(s.active_assistant_thread)
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "Chat".to_string());
    let id = next_thread_id(s);
    s.assistant_threads.push(AssistantThread {
        id,
        title: format!("Fork: {base_title}"),
        messages: forked_messages.clone(),
        applied_history: Vec::new(),
    });
    s.active_assistant_thread = s.assistant_threads.len() - 1;
    s.assistant_messages = forked_messages;
    s.applied_history.clear();
    s.assistant_editing_index = None;
    s.status_toast = Some("Forked conversation into a new thread".to_string());
}

/// Deletes thread `idx` (the only thread is cleared instead) and offers Undo in the toast.
fn delete_thread(s: &mut DesktopState, idx: usize) {
    s.abandon_assistant_turn();
    sync_active_thread(s);
    if s.assistant_threads.len() <= 1 {
        if let Some(thread) = s.assistant_threads.first().cloned() {
            s.assistant_deleted_thread = Some(DeletedAssistantThread {
                index: 0,
                thread,
                cleared: true,
            });
        }
        s.assistant_messages.clear();
        s.applied_history.clear();
        if let Some(t) = s.assistant_threads.first_mut() {
            t.title = "New Chat".to_string();
            t.messages.clear();
            t.applied_history.clear();
        }
        s.assistant_editing_index = None;
        s.toast_with_undo("Cleared conversation".to_string(), ToastUndo::DeletedThread);
        return;
    }
    if idx < s.assistant_threads.len() {
        let was_active = idx == s.active_assistant_thread;
        let thread = s.assistant_threads.remove(idx);
        let title = thread.title.clone();
        s.assistant_deleted_thread = Some(DeletedAssistantThread {
            index: idx,
            thread,
            cleared: false,
        });
        if was_active {
            let next = idx.min(s.assistant_threads.len() - 1);
            s.active_assistant_thread = next;
            let target = s.assistant_threads[next].clone();
            s.assistant_messages = target.messages;
            s.applied_history = target.applied_history;
            s.assistant_editing_index = None;
        } else if idx < s.active_assistant_thread {
            s.active_assistant_thread -= 1;
        }
        s.toast_with_undo(
            format!("Deleted thread “{title}”"),
            ToastUndo::DeletedThread,
        );
    }
}

/// The toast's Undo after [`delete_thread`]: puts the thread back where it was and opens it.
/// A cleared only thread is refilled when it is still empty, otherwise added back beside it.
pub(crate) fn restore_deleted_thread(s: &mut DesktopState) {
    let Some(deleted) = s.assistant_deleted_thread.take() else {
        return;
    };
    s.abandon_assistant_turn();
    sync_active_thread(s);
    let title = deleted.thread.title.clone();
    let reuse_empty = deleted.cleared
        && s.assistant_threads.len() == 1
        && s.assistant_threads[0].messages.is_empty();
    let idx = if reuse_empty {
        s.assistant_threads[0] = deleted.thread;
        0
    } else {
        let mut thread = deleted.thread;
        // A cleared only thread kept its slot (and id) in the list: the restored copy needs its
        // own id once that slot is in use again.
        if s.assistant_threads.iter().any(|t| t.id == thread.id) {
            thread.id = next_thread_id(s);
        }
        let idx = deleted.index.min(s.assistant_threads.len());
        s.assistant_threads.insert(idx, thread);
        idx
    };
    let target = s.assistant_threads[idx].clone();
    s.active_assistant_thread = idx;
    s.assistant_messages = target.messages;
    s.applied_history = target.applied_history;
    s.assistant_editing_index = None;
    s.assistant_renaming_thread = false;
    s.status_toast_filter = None;
    s.status_toast = Some(format!("Restored thread “{title}”"));
}

/// Reverts the conversation back to `index` (keeping `0..=index`), AND undoes any applied
/// ChangeSets that belonged to messages truncated after `index`, newest first. If one of those
/// undos is refused or fails, the revert stops there: the change sets undone so far show as
/// Undone, the rest stay applied, and no message is removed.
fn revert_to_message(s: &mut DesktopState, index: usize) {
    s.abandon_assistant_turn();
    let keep = (index + 1).min(s.assistant_messages.len());
    let truncated_ids: HashSet<ChangeSetId> = s.assistant_messages[keep..]
        .iter()
        .filter_map(|m| m.proposal.as_ref())
        .filter(|cs| cs.state == ChangeSetState::Applied)
        .map(|cs| cs.id)
        .collect();
    let mut rolled_back = 0usize;
    let mut cleared = UndoCleared::default();
    let mut position = s.applied_history.len();
    while position > 0 {
        position -= 1;
        if !truncated_ids.contains(&s.applied_history[position].id) {
            continue;
        }
        let cs = s.applied_history[position].clone();
        let Some(undone) = undo_recorded(s, &cs) else {
            // `undo_recorded` already said why; keep the transcript so nothing is lost.
            sync_active_thread(s);
            return;
        };
        cleared.0 |= undone.0;
        s.applied_history.remove(position);
        mark_undone(s, cs.id);
        rolled_back += 1;
    }
    s.assistant_messages.truncate(keep);
    s.assistant_editing_index = None;
    sync_active_thread(s);
    s.status_toast = Some(with_undo_note(
        if rolled_back > 0 {
            format!("Reverted conversation and undid {rolled_back} change(s)")
        } else {
            "Reverted conversation to checkpoint".to_string()
        },
        cleared,
    ));
}

fn delete_message_at(s: &mut DesktopState, index: usize) {
    if index >= s.assistant_messages.len() {
        return;
    }
    s.assistant_messages.remove(index);
    s.assistant_editing_index = None;
    sync_active_thread(s);
}

/// How long after arming a Revert / Delete its confirmation ignores clicks (Confirm, Cancel and
/// the armed chip): the second click of a double click lands inside it (system double-click
/// intervals default to 500 ms or less), so it can never confirm. Longer in tests, so a slow
/// test machine never lets a simulated double click outlast it.
const CONFIRM_GUARD: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_secs(5)
} else {
    std::time::Duration::from_millis(500)
};

/// Whether the armed confirmation is still inside [`CONFIRM_GUARD`].
fn confirm_guarded(s: &DesktopState) -> bool {
    s.assistant_confirm_armed_at
        .is_some_and(|armed| armed.elapsed() < CONFIRM_GUARD)
}

/// The Revert / Delete chip of message `index`: the first click arms `action` (the confirmation
/// line opens below the chips), a later click on the armed chip disarms it again.
fn arm_or_disarm(s: &mut DesktopState, index: usize, action: AssistantConfirm) {
    if s.assistant_confirm != Some((index, action)) {
        s.assistant_confirm = Some((index, action));
        s.assistant_confirm_armed_at = Some(std::time::Instant::now());
    } else if !confirm_guarded(s) {
        disarm(s);
    }
}

/// The Confirm chip: runs the armed `action` on message `index`, unless the confirmation was
/// armed less than [`CONFIRM_GUARD`] ago.
fn confirm_armed(s: &mut DesktopState, index: usize, action: AssistantConfirm) {
    if s.assistant_confirm != Some((index, action)) || confirm_guarded(s) {
        return;
    }
    disarm(s);
    match action {
        AssistantConfirm::Revert => revert_to_message(s, index),
        AssistantConfirm::Delete => delete_message_at(s, index),
    }
}

/// The Cancel chip: drops the armed confirmation once [`CONFIRM_GUARD`] has passed.
fn cancel_armed(s: &mut DesktopState) {
    if !confirm_guarded(s) {
        disarm(s);
    }
}

/// Drops the armed confirmation.
fn disarm(s: &mut DesktopState) {
    s.assistant_confirm = None;
    s.assistant_confirm_armed_at = None;
}

/// Header: `Assistant` title, plus optional Undo and Close when no OS caption buttons occupy
/// the top-right corner (`trailing <= 0.0`). When Windows / GNOME caption buttons sit over the
/// top-right (`trailing > 0.0`), Undo and Close move cleanly to the flush-right edge of
/// `thread_toolbar` directly below — matching `inspector.rs` so `×` never floats mid-header.
fn header(theme: &PhoenixTheme, can_undo: bool, dock: DockHeader) -> El {
    let leading = dock.leading;
    let trailing = dock.trailing;
    let mut header = row()
        .key("assistant-header")
        .w_full()
        .h(HEADER_HEIGHT)
        .pl(DRAWER_PADDING + leading.max(0.0))
        .pr(DRAWER_PADDING + trailing.max(0.0))
        .gap(ui::GAP_INLINE)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .window_drag()
        .on_secondary_press(|s: &mut DesktopState, press, tx| {
            crate::panel_dock::open_dock_menu_at(s, DockPanel::Assistant, press, tx);
        })
        .child(
            text("Assistant")
                .key("assistant-title")
                .font(TYPE_BODY_SEMIBOLD)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if trailing <= 0.0 {
        if can_undo {
            header = header.child(undo_button(theme));
        }
        header = header
            .child(dock.move_button(DockPanel::Assistant, theme))
            .child(close_button(theme));
    }
    header
}

/// Dedicated compact thread toolbar right below the header: full-width active thread switcher
/// pill + `+ New` thread button, plus flush-right Undo & Close when OS caption buttons occupy
/// the top-right titlebar corner.
fn thread_toolbar(
    state: &DesktopState,
    theme: &PhoenixTheme,
    can_undo: bool,
    dock: DockHeader,
) -> El {
    let trailing = dock.trailing;
    let active_title = state
        .assistant_threads
        .get(state.active_assistant_thread)
        .map(|t| t.title.as_str())
        .unwrap_or("New Chat");
    let thread_count = state.assistant_threads.len().max(1);
    let mut bar = row()
        .key("assistant-thread-bar")
        .w_full()
        .h(32.0)
        .px(DRAWER_PADDING)
        .gap(ui::GAP_INLINE)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(
            row()
                .key("assistant-thread-switcher")
                .grow(1.0)
                .min_w(0.0)
                .h(24.0)
                .px(6.0)
                .gap(5.0)
                .radius(5.0)
                .continuous_corners()
                .center_y()
                .role("button")
                .label("Switch assistant thread")
                .help(format!("Threads ({thread_count}) · click to manage"))
                .press_scale(0.96)
                .fill(if state.assistant_threads_open {
                    theme.selrow
                } else {
                    theme.ctl
                })
                .hover_fill(theme.hover)
                .on_press(|s: &mut DesktopState| {
                    sync_active_thread(s);
                    s.assistant_threads_open = !s.assistant_threads_open;
                })
                .child(
                    text(active_title)
                        .key("assistant-thread-name")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(icon(&assets::CARET_DOWN, 11.0).color(theme.text_tertiary)),
        )
        .child(
            el().key("assistant-new-thread")
                .size(24.0, 24.0)
                .radius(5.0)
                .continuous_corners()
                .center()
                .role("button")
                .label("New chat thread")
                .help("New chat thread")
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.ctl)
                .hover_fill(theme.hover)
                .on_press(|s: &mut DesktopState| create_new_thread(s))
                .child(icon(&assets::PLUS, 13.0).color(theme.text_secondary)),
        );
    if trailing > 0.0 {
        if can_undo {
            bar = bar.child(undo_button(theme));
        }
        bar = bar
            .child(dock.move_button(DockPanel::Assistant, theme))
            .child(close_button(theme));
    }
    bar
}

/// Collapsible thread switcher / rename / delete drawer right beneath the Assistant header.
fn threads_panel(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut panel = col()
        .key("assistant-threads-panel")
        .w_full()
        .max_h(190.0)
        .px(10.0)
        .py(8.0)
        .gap(4.0)
        .fill(theme.surface)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0)
        .child(
            row()
                .w_full()
                .center_y()
                .pb(2.0)
                .child(
                    text(format!("THREADS ({})", state.assistant_threads.len()))
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.text_tertiary)
                        .grow(1.0),
                )
                .child(
                    el().key("assistant-rename-toggle")
                        .h(20.0)
                        .px(6.0)
                        .radius(4.0)
                        .center()
                        .role("button")
                        .help("Rename active thread")
                        .press_scale(0.96)
                        .hover_fill(theme.hover)
                        .child(text("Rename").font(TYPE_MICRO).color(theme.accent))
                        .on_press(|s: &mut DesktopState| {
                            s.assistant_renaming_thread = !s.assistant_renaming_thread;
                            if s.assistant_renaming_thread
                                && let Some(t) = s.assistant_threads.get(s.active_assistant_thread)
                            {
                                s.assistant_rename_input = t.title.clone();
                                s.assistant_rename_edit.replace_text(t.title.clone());
                            }
                        }),
                ),
        );

    if state.assistant_renaming_thread {
        panel = panel.child(
            row()
                .key("assistant-rename-row")
                .w_full()
                .h(26.0)
                .px(6.0)
                .gap(4.0)
                .radius(5.0)
                .center_y()
                .fill(theme.card)
                .border(1.0, theme.accent.alpha(0.5))
                .child(
                    text_input(&state.assistant_rename_edit, TYPE_MICRO)
                        .key("assistant-rename-input")
                        .grow(1.0)
                        .min_w(0.0)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .on_edit(|s: &mut DesktopState| &mut s.assistant_rename_edit)
                        .on_input_change(|s: &mut DesktopState, _tx| {
                            s.assistant_rename_input
                                .clone_from(&s.assistant_rename_edit.text);
                        })
                        .on_submit(|s: &mut DesktopState, _tx| {
                            let title = s.assistant_rename_input.trim().to_string();
                            if !title.is_empty()
                                && let Some(t) =
                                    s.assistant_threads.get_mut(s.active_assistant_thread)
                            {
                                t.title = title;
                            }
                            s.assistant_renaming_thread = false;
                        }),
                ),
        );
    }

    for (idx, thread) in state.assistant_threads.iter().enumerate() {
        let active = idx == state.active_assistant_thread;
        let msg_count = if active {
            state.assistant_messages.len()
        } else {
            thread.messages.len()
        };
        panel = panel.child(
            row()
                .key(format!("assistant-thread-row-{idx}"))
                .w_full()
                .h(26.0)
                .px(6.0)
                .gap(ui::GAP_INLINE)
                .radius(5.0)
                .center_y()
                .fill(if active {
                    theme.accent.alpha(0.14)
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(theme.hover)
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .h_full()
                        .center_y()
                        .gap(ui::GAP_INLINE)
                        .role("button")
                        .on_press(move |s: &mut DesktopState| load_thread(s, idx))
                        .child(
                            text(&thread.title)
                                .font(TYPE_MICRO_CONTROL)
                                .color(if active {
                                    theme.accent
                                } else {
                                    theme.text_primary
                                })
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(
                            text(format!("{msg_count}"))
                                .font(TYPE_MICRO)
                                .color(theme.text_tertiary),
                        ),
                )
                .child(
                    el().key(format!("assistant-thread-del-{idx}"))
                        .size(20.0, 20.0)
                        .radius(4.0)
                        .center()
                        .role("button")
                        .help("Delete thread")
                        .hover_fill(theme.destructive.alpha(0.18))
                        .child(icon(&assets::X_MARK, 11.0).color(theme.text_tertiary))
                        .on_press(move |s: &mut DesktopState| delete_thread(s, idx)),
                ),
        );
    }
    panel
}

fn undo_button(theme: &PhoenixTheme) -> El {
    row()
        .key("assistant-undo")
        .h(26.0)
        .px(8.0)
        .gap(5.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .fill(theme.ctl)
        .hover_fill(theme.hover)
        .border(1.0, theme.border)
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Undo last change")
        .help("Undo last applied AI change")
        .focusable(true)
        .press_scale(0.96)
        .on_press(|s: &mut DesktopState| undo_last_change(s))
        .child(icon(&assets::UNDO, ui::ICON_INLINE).color(theme.text_secondary))
        .child(
            text("Undo")
                .font(TYPE_MICRO_CONTROL)
                .color(theme.text_primary),
        )
}

fn close_button(theme: &PhoenixTheme) -> El {
    el().key("assistant-close")
        .size(26.0, 26.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label("Close assistant")
        .help("Close Assistant")
        .focusable(true)
        .press_scale(0.96)
        .hover_fill(theme.hover)
        .on_press(|s: &mut DesktopState| s.assistant_open = false)
        .child(icon(&assets::X_MARK, ui::ICON_ROW).color(theme.text_secondary))
}

/// Dense desktop message feed: an 8 pt vertical rhythm with smooth edge fades and full
/// per-message edit / fork / revert / regenerate / delete / copy controls.
fn transcript(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut log = col()
        .key("assistant-transcript")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(DRAWER_PADDING)
        .pt(10.0)
        .pb(FOOTER_PADDING)
        .gap(10.0)
        .scroll(ScrollSpec::stick_bottom())
        .scroll_edge_fade(14.0);
    if state.assistant_messages.is_empty() {
        log = log.child(empty_state(state, theme));
    }
    for (i, msg) in state.assistant_messages.iter().enumerate() {
        log = log.child(message_card(state, i, msg, theme));
    }
    if let Some(view) = state.assistant_stream_view() {
        log = log.child(streaming_card(&view, theme));
    }
    if let Some(card) = caption_confirm_card(state, theme) {
        log = log.child(card);
    }
    log
}

/// The answer being written: the text so far (or what the assistant is doing) with a Stop control
/// in the composer. Not part of the thread until it finishes.
fn streaming_card(view: &crate::assistant_llm::StreamView, theme: &PhoenixTheme) -> El {
    let body = if view.text.is_empty() {
        view.status.clone()
    } else {
        view.text.clone()
    };
    col()
        .key("assistant-streaming")
        .w_full()
        .gap(ui::GAP_INLINE)
        .padding(10.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            text(format!("ASSISTANT · {}", view.model))
                .key("assistant-streaming-role")
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.accent),
        )
        .child(
            text(body)
                .key("assistant-streaming-text")
                .font(TYPE_META)
                .color(if view.text.is_empty() {
                    theme.text_tertiary
                } else {
                    theme.text_primary
                })
                .w_full()
                .wrap_anywhere(),
        )
}

/// "Send this image to <host>?" when the assistant asked to describe an image with a remote
/// vision model: nothing is sent until the user presses Send.
fn caption_confirm_card(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    let confirm = state
        .caption_confirm()
        .filter(|c| c.source == crate::ai_vision::CaptionSource::Assistant)?;
    Some(
        col()
            .key("assistant-caption-confirm")
            .w_full()
            .gap(ui::GAP_INLINE)
            .padding(10.0)
            .radius(ui::RADIUS_PANEL)
            .continuous_corners()
            .fill(theme.card)
            .border(1.0, theme.accent)
            .child(
                text(format!(
                    "Send a scaled-down copy of the selected image to {}?",
                    confirm.host
                ))
                .font(TYPE_META)
                .color(theme.text_primary)
                .w_full()
                .wrap(),
            )
            .child(
                row()
                    .gap(ui::GAP_INLINE)
                    .child(
                        crate::settings::small_button(
                            "assistant-caption-send",
                            "Send image",
                            &assets::CHECK,
                            theme,
                        )
                        .on_press(|s: &mut DesktopState| s.confirm_caption()),
                    )
                    .child(
                        crate::settings::small_button(
                            "assistant-caption-cancel",
                            "Don't send",
                            &assets::X_MARK,
                            theme,
                        )
                        .on_press(|s: &mut DesktopState| s.cancel_caption_confirm()),
                    ),
            ),
    )
}

fn empty_state(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let scope_label = if state.multi_selection.len() > 1 {
        format!("{} items selected", state.multi_selection.len())
    } else if state.selected_item.is_some() {
        "1 item selected".to_string()
    } else if let Some(f) = state.active_folder.and_then(|id| state.folder(id)) {
        format!("Folder: {}", f.name)
    } else {
        format!("{} items in library", state.total_items)
    };

    let recipes: &[(&str, &str, &str, &rune::Icon, Color)] = &[
        (
            "Auto-tag selection",
            "Run WD3 / ComfyUI prompt tagger",
            "/autotag",
            &assets::SPARKLE,
            rgba(167, 139, 250, 1.0),
        ),
        (
            "Find untagged items",
            "Jump to items missing tags",
            "Find untagged items",
            &assets::TAG_OFF,
            rgba(96, 165, 250, 1.0),
        ),
        (
            "Rate selected 4★",
            "Stage a reversible ChangeSet",
            "Rate selected items 4★",
            &assets::STAR_FILLED,
            rgba(251, 191, 36, 1.0),
        ),
        (
            "Find visual duplicates",
            "Scan exact & matching dimensions",
            "Find duplicate files",
            &assets::DUPLICATES,
            rgba(45, 212, 191, 1.0),
        ),
    ];

    let mut cards = col().w_full().gap(ui::GAP_INLINE);
    for (idx, &(title, sub, prompt, glyph, tint)) in recipes.iter().enumerate() {
        cards = cards.child(
            row()
                .key(format!("assistant-recipe-{idx}"))
                .w_full()
                .h(46.0)
                .px(10.0)
                .gap(9.0)
                .center_y()
                .radius(9.0)
                .continuous_corners()
                .fill(theme.card)
                .hover_fill(theme.hover)
                .border(1.0, theme.border)
                .press_scale(0.97)
                .role("button")
                .label(title)
                .focusable(true)
                .on_press(move |s: &mut DesktopState| {
                    s.set_assistant_input(prompt);
                    submit_prompt(s);
                })
                .child(
                    el().size(28.0, 28.0)
                        .radius(7.0)
                        .center()
                        .fill(tint.alpha(0.15))
                        .border(1.0, tint.alpha(0.32))
                        .child(icon(glyph, ui::ICON_INLINE).color(tint)),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(title)
                                .font(TYPE_META_SEMIBOLD)
                                .color(theme.text_primary)
                                .truncate(),
                        )
                        .child(
                            text(sub)
                                .font(TYPE_MICRO)
                                .color(theme.text_tertiary)
                                .truncate(),
                        ),
                )
                .child(icon(&assets::CARET_RIGHT, 11.0).color(theme.text_tertiary)),
        );
    }

    col()
        .key("assistant-empty")
        .w_full()
        .pt(8.0)
        .gap(12.0)
        .items_center()
        .child(
            col()
                .w_full()
                .padding(14.0)
                .gap(ui::GAP_ROW)
                .items_center()
                .radius(10.0)
                .continuous_corners()
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(
                    el().size(34.0, 34.0)
                        .radius(9.0)
                        .center()
                        .fill(theme.accent.alpha(0.16))
                        .border(1.0, theme.accent.alpha(0.38))
                        .child(icon(&assets::SPARKLE, 17.0).color(theme.accent)),
                )
                .child(
                    text("Suzaku Studio Agent")
                        .font(TYPE_BODY_SEMIBOLD)
                        .color(theme.text_primary),
                )
                .child(
                    text(EMPTY_HINT)
                        .key("assistant-empty-text")
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .align(Align::Center)
                        .w_full()
                        .wrap(),
                )
                .child(
                    row()
                        .h(22.0)
                        .px(9.0)
                        .center()
                        .radius(11.0)
                        .fill(theme.accent.alpha(0.14))
                        .border(1.0, theme.accent.alpha(0.30))
                        .child(
                            text(scope_label)
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.accent)
                                .truncate(),
                        ),
                ),
        )
        .child(cards)
}

fn msg_action_chip(
    key: String,
    label: &'static str,
    tip: &'static str,
    theme: &PhoenixTheme,
    destructive: bool,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .h(20.0)
        .px(5.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(label)
        .help(tip)
        .press_scale(0.96)
        .hover_fill(if destructive {
            theme.destructive.alpha(0.16)
        } else {
            theme.hover
        })
        .child(text(label).font(TYPE_MICRO).color(if destructive {
            theme.destructive
        } else {
            theme.text_tertiary
        }))
        .on_press_tx(on_press)
}

/// Labels of a confirmable message action: `(key slug, chip label, chip help, question,
/// Confirm label, Confirm help)`.
fn confirm_texts(
    action: AssistantConfirm,
) -> (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
) {
    match action {
        AssistantConfirm::Revert => (
            "revert",
            "Revert",
            "Revert conversation and undo later AI changes",
            "Remove the later messages and undo their changes?",
            "Confirm revert",
            "Remove the later messages and undo their applied changes",
        ),
        AssistantConfirm::Delete => (
            "del",
            "Delete",
            "Delete this message",
            "Delete this message?",
            "Confirm delete",
            "Delete this message for good",
        ),
    }
}

/// The Revert or Delete chip of message `index`. Its first click arms it (it stays where it
/// is, tinted, and [`confirm_line`] opens below the chips); a later click disarms it.
fn confirm_chip(
    state: &DesktopState,
    index: usize,
    action: AssistantConfirm,
    theme: &PhoenixTheme,
) -> El {
    let armed = state.assistant_confirm == Some((index, action));
    let (slug, label, help, ..) = confirm_texts(action);
    let chip = msg_action_chip(
        format!("msg-{index}-{slug}"),
        label,
        help,
        theme,
        armed || action == AssistantConfirm::Delete,
        move |s: &mut DesktopState, _tx: &mut Tx| arm_or_disarm(s, index, action),
    );
    if armed {
        chip.fill(theme.destructive.alpha(0.12))
    } else {
        chip
    }
}

/// The question an armed Revert / Delete asks, on its own line below the message's chips, with
/// the Confirm and Cancel chips. Confirm sits at the far side from the chips (left on a
/// right-aligned user message, right on an assistant message), Cancel at their side: a double
/// click on the chip stays off Confirm on another line, and also when the line pushes the
/// chips up (the transcript sticks to the bottom). [`CONFIRM_GUARD`] covers the rest.
fn confirm_line(index: usize, action: AssistantConfirm, is_user: bool, theme: &PhoenixTheme) -> El {
    let (slug, _, _, question, confirm_label, confirm_help) = confirm_texts(action);
    let confirm = msg_action_chip(
        format!("msg-{index}-{slug}-confirm"),
        confirm_label,
        confirm_help,
        theme,
        true,
        move |s: &mut DesktopState, _tx: &mut Tx| confirm_armed(s, index, action),
    );
    let cancel = msg_action_chip(
        format!("msg-{index}-confirm-cancel"),
        "Cancel",
        "Keep this message",
        theme,
        false,
        |s: &mut DesktopState, _tx: &mut Tx| cancel_armed(s),
    );
    let question = text(question)
        .key(format!("msg-{index}-confirm-question"))
        .font(TYPE_MICRO)
        .color(theme.text_secondary)
        .grow(1.0)
        .min_w(0.0)
        .wrap();
    let (first, last) = if is_user {
        (confirm, cancel)
    } else {
        (cancel, confirm)
    };
    row()
        .key(format!("msg-{index}-confirm-line"))
        .w_full()
        .gap(ui::GAP_INLINE)
        .center_y()
        .child(first)
        .child(question)
        .child(last)
}

fn message_card(
    state: &DesktopState,
    index: usize,
    msg: &AssistantMessage,
    theme: &PhoenixTheme,
) -> El {
    let is_user = msg.role == "user";
    let is_editing = state.assistant_editing_index == Some(index);
    let content_for_copy = msg.content.clone();
    let content_for_edit = msg.content.clone();

    let mut actions = row()
        .key(format!("msg-{index}-actions"))
        .gap(2.0)
        .center_y();
    if is_user {
        actions = actions.child(msg_action_chip(
            format!("msg-{index}-edit"),
            "Edit",
            "Edit message and re-run from here",
            theme,
            false,
            move |s: &mut DesktopState, tx: &mut Tx| {
                s.assistant_editing_index = Some(index);
                s.set_assistant_input(&content_for_edit);
                tx.focus_when_shown("assistant-input-field", false);
            },
        ));
    } else {
        actions = actions.child(msg_action_chip(
            format!("msg-{index}-regen"),
            "Retry",
            "Regenerate this response",
            theme,
            false,
            move |s: &mut DesktopState, _tx: &mut Tx| {
                if let Some(prev_user) = s.assistant_messages[..index]
                    .iter()
                    .rev()
                    .find(|m| m.role == "user")
                    .map(|m| m.content.clone())
                {
                    s.assistant_messages.truncate(index);
                    if s.assistant_chat_target().is_some() && !s.assistant_busy() {
                        s.start_assistant_turn();
                    } else {
                        respond(s, intent_label(&prev_user));
                    }
                    sync_active_thread(s);
                }
            },
        ));
    }
    actions = actions
        .child(msg_action_chip(
            format!("msg-{index}-fork"),
            "Fork",
            "Branch into a new thread from this message",
            theme,
            false,
            move |s: &mut DesktopState, _tx: &mut Tx| fork_thread_at(s, index),
        ))
        .child(confirm_chip(state, index, AssistantConfirm::Revert, theme))
        .child(msg_action_chip(
            format!("msg-{index}-copy"),
            "Copy",
            "Copy message text",
            theme,
            false,
            move |s: &mut DesktopState, tx: &mut Tx| {
                tx.copy(content_for_copy.clone());
                s.status_toast = Some("Copied message".to_string());
            },
        ))
        .child(confirm_chip(state, index, AssistantConfirm::Delete, theme));
    let mut card = if is_user {
        col().key(format!("msg-{index}")).w_full().gap(4.0).child(
            col()
                .w_full()
                .padding(10.0)
                .gap(3.0)
                .radius(ui::RADIUS_PANEL)
                .continuous_corners()
                .fill(if is_editing {
                    theme.accent_fill
                } else {
                    theme.accent.alpha(if theme.dark { 0.16 } else { 0.11 })
                })
                .border(
                    1.0,
                    if is_editing {
                        theme.accent
                    } else {
                        theme.accent.alpha(if theme.dark { 0.16 } else { 0.11 })
                    },
                )
                .border(
                    1.0,
                    if is_editing {
                        theme.accent
                    } else {
                        theme.accent.alpha(0.24)
                    },
                )
                .child(
                    text(if is_editing { "YOU · EDITING" } else { "YOU" })
                        .key(format!("msg-{index}-role"))
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(if is_editing {
                            theme.on_accent
                        } else {
                            theme.accent_ink(ui::composite_over(
                                theme.accent.alpha(if theme.dark { 0.16 } else { 0.11 }),
                                theme.sidebar,
                            ))
                        }),
                )
                .child(
                    text(&msg.content)
                        .key(format!("msg-{index}-text"))
                        .font(TYPE_META)
                        .color(if is_editing {
                            theme.on_accent
                        } else {
                            theme.text_primary
                        })
                        .w_full()
                        .wrap_anywhere(),
                ),
        )
    } else {
        col()
            .key(format!("msg-{index}"))
            .w_full()
            .gap(ui::GAP_INLINE)
            .padding(10.0)
            .radius(ui::RADIUS_PANEL)
            .continuous_corners()
            .fill(theme.card)
            .border(1.0, theme.border)
            .child(
                text("ASSISTANT")
                    .key(format!("msg-{index}-role"))
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(theme.accent),
            )
            .child(
                text(&msg.content)
                    .key(format!("msg-{index}-text"))
                    .font(TYPE_META)
                    .color(theme.text_primary)
                    .w_full()
                    .wrap_anywhere(),
            )
    };
    if let Some(cs) = &msg.proposal {
        card = card.child(changeset_card(state, cs, theme));
    }
    let actions_row = if is_user {
        row().w_full().justify_end().opacity(0.75).child(actions)
    } else {
        row().w_full().opacity(0.72).child(actions)
    };
    card = card.child(actions_row);
    if let Some((_, action)) = state.assistant_confirm.filter(|(armed, _)| *armed == index) {
        card = card.child(confirm_line(index, action, is_user, theme));
    }
    card
}

fn changeset_card(state: &DesktopState, cs: &ChangeSet, theme: &PhoenixTheme) -> El {
    let destructive = cs.has_destructive_ops();
    let affected = cs
        .ops
        .iter()
        .map(ChangeOp::item_id)
        .collect::<HashSet<ItemId>>()
        .len();

    let mut card = col()
        .key(format!("changeset-{}", cs.id.0))
        .w_full()
        .gap(ui::GAP_ROW)
        .padding(CARD_PADDING)
        .radius(ui::RADIUS_SMALL)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            row()
                .key(format!("changeset-{}-head", cs.id.0))
                .w_full()
                .gap(ui::GAP_ROW)
                // Start-aligned so the state badge keeps its own 18pt height instead of being
                // stretched to the summary's height.
                .items_start()
                .child(
                    text(&cs.summary)
                        .key(format!("changeset-{}-summary", cs.id.0))
                        .font(TYPE_META_SEMIBOLD)
                        .color(theme.text_primary)
                        // A summary can name files or folders, so it may break inside a token.
                        .wrap_anywhere()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(state_badge(cs.id, cs.state, theme)),
        )
        .child(
            text(counts_line(affected, cs.ops.len()))
                .key(format!("changeset-{}-meta", cs.id.0))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        );
    if destructive {
        card = card.child(destructive_badge(cs, theme));
    }
    card = card.child(op_table(state, cs, theme));
    if cs.state == ChangeSetState::Proposed {
        card = card.child(actions_row(cs, theme));
    }
    card
}

/// `(ink, fill)` for a ChangeSet state badge, tuned to clear WCAG AA (>= 4.5:1) when
/// composited on `theme.card` in both dark and light modes.
fn state_badge_colors(state: ChangeSetState, theme: &PhoenixTheme) -> (Color, Color) {
    if theme.dark {
        match state {
            ChangeSetState::Proposed | ChangeSetState::Applied => {
                (rgba(147, 197, 253, 1.0), rgba(59, 130, 246, 0.16))
            }
            ChangeSetState::Undone => (rgba(212, 212, 220, 1.0), theme.ctl),
            ChangeSetState::Rejected => (rgba(253, 164, 175, 1.0), rgba(251, 79, 104, 0.16)),
        }
    } else {
        match state {
            ChangeSetState::Proposed | ChangeSetState::Applied => {
                (rgba(29, 78, 216, 1.0), rgba(37, 99, 235, 0.10))
            }
            ChangeSetState::Undone => (theme.text_secondary, theme.ctl),
            ChangeSetState::Rejected => (rgba(190, 18, 60, 1.0), rgba(225, 29, 72, 0.10)),
        }
    }
}

/// `(ink, fill, border)` for the destructive warning badge, clearing WCAG AA in both themes.
fn destructive_badge_colors(theme: &PhoenixTheme) -> (Color, Color, Color) {
    if theme.dark {
        (
            rgba(253, 164, 175, 1.0),
            rgba(251, 79, 104, 0.16),
            rgba(251, 79, 104, 0.40),
        )
    } else {
        (
            rgba(190, 18, 60, 1.0),
            rgba(225, 29, 72, 0.10),
            rgba(225, 29, 72, 0.35),
        )
    }
}

fn state_badge(id: ChangeSetId, state: ChangeSetState, theme: &PhoenixTheme) -> El {
    let label = match state {
        ChangeSetState::Proposed => "Proposed",
        ChangeSetState::Applied => "Applied",
        ChangeSetState::Undone => "Undone",
        ChangeSetState::Rejected => "Rejected",
    };
    let (ink, fill) = state_badge_colors(state, theme);
    el().key(format!("changeset-{}-state", id.0))
        .h(18.0)
        .px(6.0)
        .radius(4.0)
        .center()
        // Rigid: the summary gives up width, never the badge.
        .shrink_by(0.0)
        .fill(fill)
        .child(text(label).font(TYPE_MICRO_CONTROL).color(ink))
}

/// `"1 item · 1 change"` / `"3 items · 4 changes"`.
fn counts_line(items: usize, ops: usize) -> String {
    format!(
        "{} · {}",
        count_label(items, "item", "items"),
        count_label(ops, "change", "changes")
    )
}

/// `"{n} {singular}"` or `"{n} {plural}"`, so counts read as natural English.
fn count_label(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("{n} {singular}")
    } else {
        format!("{n} {plural}")
    }
}

fn destructive_badge(cs: &ChangeSet, theme: &PhoenixTheme) -> El {
    let trash = cs
        .ops
        .iter()
        .filter(|op| matches!(op, ChangeOp::MoveToTrash { .. }))
        .count();
    let label = if trash > 0 {
        format!(
            "Destructive · {}",
            count_label(trash, "move to trash", "moves to trash")
        )
    } else {
        "Destructive changes".to_string()
    };
    let (ink, fill, border) = destructive_badge_colors(theme);
    row()
        .key(format!("changeset-{}-destructive", cs.id.0))
        // Hugs its label, and is capped at the card's content column as a belt-and-braces bound.
        .w_fit()
        .max_w(CONTENT_WIDTH - 2.0 * CARD_PADDING)
        .gap(ui::GAP_INLINE)
        .px(8.0)
        .py(3.0)
        .radius(5.0)
        .items_center()
        .fill(fill)
        .border(1.0, border)
        .child(
            text(label)
                .key(format!("changeset-{}-destructive-text", cs.id.0))
                .font(TYPE_MICRO)
                .color(ink)
                .wrap()
                .shrink(),
        )
}

fn actions_row(cs: &ChangeSet, theme: &PhoenixTheme) -> El {
    let id = cs.id;
    row()
        .key(format!("changeset-{}-actions", id.0))
        .w_full()
        .gap(ui::GAP_INLINE)
        .child(
            el().key(format!("changeset-{}-apply", id.0))
                .grow(1.0)
                .h(26.0)
                .radius(5.0)
                // `center()` (not `justify_center()`) so the label sits on the vertical centre
                // line of the button, not flush with its top edge.
                .center()
                .fill(theme.accent_fill)
                .hover_fill(theme.action_hover())
                .cursor(Cursor::Pointer)
                .role("button")
                .label("Apply change")
                .focusable(true)
                .on_press(move |s: &mut DesktopState| apply_changeset(s, id))
                .child(
                    text("Apply")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(theme.on_accent),
                ),
        )
        .child(
            el().key(format!("changeset-{}-reject", id.0))
                .grow(1.0)
                .h(26.0)
                .radius(5.0)
                .center()
                .fill(theme.ctl)
                .hover_fill(theme.hover)
                .border(1.0, theme.border)
                .cursor(Cursor::Pointer)
                .role("button")
                .label("Reject change")
                .focusable(true)
                .on_press(move |s: &mut DesktopState| reject_changeset(s, id))
                .child(
                    text("Reject")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(theme.text_primary),
                ),
        )
}

/// Docked bottom chrome: the compact quick-action strip above the pane's bottom hairline, then
/// the prompt composer sitting flush on the window's bottom edge.
fn footer(state: &DesktopState, theme: &PhoenixTheme) -> El {
    col()
        .key("assistant-footer")
        .w_full()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(suggestion_row(theme))
        .child(model_line(state, theme))
        .child(composer(state, theme))
}

/// One quiet line under the chips saying who answers and what leaves the computer.
fn model_line(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let line = match state.assistant_chat_target() {
        None => "Built-in assistant: runs on this computer. Pick a chat model in Settings → AI Models to use one.".to_string(),
        Some(t) if t.remote => format!(
            "{} on {}: your messages and item ids, names and ratings are sent there. Images never are.",
            t.model, t.host
        ),
        Some(t) => format!("{} on this computer.", t.model),
    };
    text(line)
        .key("assistant-model-line")
        .font(TYPE_MICRO)
        .color(theme.text_tertiary)
        .w_full()
        .wrap()
        .px(10.0)
        .pb(4.0)
}

fn suggestion_row(theme: &PhoenixTheme) -> El {
    row()
        .key("assistant-suggestions")
        .w_full()
        .flex_wrap()
        .px(10.0)
        .py(6.0)
        .gap(5.0)
        .children(SUGGESTIONS.iter().enumerate().map(|(i, (label, _))| {
            let label = *label;
            el().key(format!("assistant-chip-{i}"))
                .h(22.0)
                .px(8.0)
                .radius(11.0)
                .continuous_corners()
                .center()
                .press_scale(0.96)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .cursor(Cursor::Pointer)
                .role("button")
                .label(label)
                .focusable(true)
                .on_press(move |s: &mut DesktopState| run_suggestion(s, label))
                .child(
                    text(label)
                        .key(format!("assistant-chip-{i}-label"))
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary)
                        .wrap(),
                )
        }))
}

/// Recessed single-line prompt field plus a compact send control, docked on the bottom hairline.
fn composer(state: &DesktopState, theme: &PhoenixTheme) -> El {
    row()
        .key("assistant-composer")
        .w_full()
        .h(COMPOSER_HEIGHT)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(
            row()
                .key("assistant-input")
                .grow(1.0)
                .min_w(0.0)
                .h(COMPOSER_FIELD_HEIGHT)
                .px(11.0)
                .radius(13.0)
                .continuous_corners()
                .center_y()
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .child(composer_text(state, theme)),
        )
        .child(if state.assistant_busy() {
            stop_button(theme)
        } else {
            send_button(theme)
        })
}

/// The real single-line prompt field bound to `assistant_edit`: the runtime applies typing,
/// paste and selection to that model, `on_input_change` mirrors it into `assistant_input`, and
/// Enter sends. A fixed-height field with its line centred keeps the placeholder and the typed
/// text on the composer's optical centre line.
fn composer_text(state: &DesktopState, theme: &PhoenixTheme) -> El {
    text_input(&state.assistant_edit, TYPE_CONTROL)
        .key("assistant-input-field")
        .single_line()
        .max_len(PROMPT_MAX_LEN)
        .h(COMPOSER_FIELD_HEIGHT - 2.0)
        .grow(1.0)
        .min_w(0.0)
        .align_y(Align::Center)
        .fill(Color::TRANSPARENT)
        .focusable(true)
        .label("Prompt for the assistant")
        .placeholder(PROMPT_PLACEHOLDER, theme.text_tertiary)
        .color(theme.text_primary)
        .caret_color(theme.accent)
        .selection_color(theme.accent.alpha(0.25))
        .on_edit(|s: &mut DesktopState| &mut s.assistant_edit)
        .on_input_change(|s: &mut DesktopState, _tx| {
            s.assistant_input.clone_from(&s.assistant_edit.text);
        })
        .on_submit(|s: &mut DesktopState, _tx| submit_prompt(s))
}

fn send_button(theme: &PhoenixTheme) -> El {
    el().key("assistant-send")
        .size(26.0, 26.0)
        .radius(13.0)
        .center()
        .press_scale(0.96)
        .fill(theme.accent_fill)
        .hover_fill(theme.action_hover())
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Send prompt")
        .help("Send prompt (Enter)")
        .focusable(true)
        .on_press(|s: &mut DesktopState| submit_prompt(s))
        .child(icon(&assets::CARET_RIGHT, ui::ICON_INLINE).color(theme.on_accent))
}

fn stop_button(theme: &PhoenixTheme) -> El {
    el().key("assistant-stop")
        .size(26.0, 26.0)
        .radius(13.0)
        .center()
        .press_scale(0.96)
        .fill(theme.ctl_strong)
        .hover_fill(theme.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Stop answering")
        .help("Stop the answer (the text so far is kept)")
        .focusable(true)
        .on_press(|s: &mut DesktopState| s.cancel_assistant_turn())
        .child(icon(&assets::X_MARK, ui::ICON_INLINE).color(theme.text_primary))
}

/// Shown when Apply or Undo is pressed with no library open: there is no op log to write to.
const NO_LIBRARY_TEXT: &str = "Open a library to apply assistant changes";

/// Applies a proposed ChangeSet through the op log on the open library. Only once every op was
/// written is the proposal marked `Applied` (under the id the op log recorded it with), pushed
/// on `applied_history` and announced with an Undo toast. Read-Only Mode, a running Action, a
/// missing library or a failing op leave it `Proposed` and say why in the toast.
fn apply_changeset(s: &mut DesktopState, id: ChangeSetId) {
    let Some(index) = s.assistant_messages.iter().position(|msg| {
        msg.proposal
            .as_ref()
            .is_some_and(|cs| cs.id == id && cs.state == ChangeSetState::Proposed)
    }) else {
        return;
    };
    let Some(proposal) = s.assistant_messages[index].proposal.clone() else {
        return;
    };
    if s.reject_if_item_edit_blocked("apply assistant changes") {
        return;
    }
    let Some(lib) = s.live_library.clone() else {
        s.status_toast_filter = None;
        s.status_toast = Some(NO_LIBRARY_TEXT.to_string());
        return;
    };
    let recorded = match lib.apply_change_set(&proposal) {
        Ok((recorded, _)) => recorded,
        Err(e) => {
            s.status_toast_filter = None;
            s.status_toast = Some(format!("Could not apply: {e}"));
            return;
        }
    };
    if let Some(msg_proposal) = s.assistant_messages[index].proposal.as_mut() {
        msg_proposal.id = recorded.id;
        msg_proposal.state = ChangeSetState::Applied;
    }
    let cleared = UndoCleared(s.refresh_after_change_set(&recorded.ops));
    let summary = recorded.summary.clone();
    let recorded_id = recorded.id;
    s.applied_history.push(recorded);
    sync_active_thread(s);
    s.toast_with_undo(
        with_undo_note(format!("Applied: {summary}"), cleared),
        ToastUndo::AssistantChange(recorded_id),
    );
}

/// Undoes the applied change set `cs` through the op log (one transaction, from the inverses
/// recorded at apply time) and refreshes the views. `false`, with the reason in the toast, when
/// Read-Only Mode, a running Action, a missing library or the database refused it: then
/// nothing was written.
fn undo_recorded(s: &mut DesktopState, cs: &ChangeSet) -> Option<UndoCleared> {
    if s.reject_if_item_edit_blocked("undo assistant changes") {
        return None;
    }
    let Some(lib) = s.live_library.clone() else {
        s.status_toast_filter = None;
        s.status_toast = Some(NO_LIBRARY_TEXT.to_string());
        return None;
    };
    match lib.undo_change_set(cs) {
        Ok(_) => Some(UndoCleared(s.refresh_after_change_set(&cs.ops))),
        Err(e) => {
            s.status_toast_filter = None;
            s.status_toast = Some(format!("Could not undo “{}”: {e}", cs.summary));
            None
        }
    }
}

/// Whether an assistant apply or undo cleared the desktop's own Undo history (see
/// [`DesktopState::refresh_after_change_set`]).
#[derive(Clone, Copy, Default)]
struct UndoCleared(bool);

/// Appended to the toast of an assistant apply / undo / revert that cleared the desktop's own
/// Undo history, so the lost Ctrl+Z steps are not a surprise.
const UNDO_CLEARED_NOTE: &str = " · earlier edits can no longer be undone";

/// `message`, plus [`UNDO_CLEARED_NOTE`] when `cleared`.
fn with_undo_note(message: String, cleared: UndoCleared) -> String {
    if cleared.0 {
        message + UNDO_CLEARED_NOTE
    } else {
        message
    }
}

/// Marks every proposal recorded under `id` as `Undone`.
fn mark_undone(s: &mut DesktopState, id: ChangeSetId) {
    for proposal in s
        .assistant_messages
        .iter_mut()
        .filter_map(|msg| msg.proposal.as_mut())
    {
        if proposal.id == id {
            proposal.state = ChangeSetState::Undone;
        }
    }
}

/// Marks a proposed ChangeSet `Rejected` and shows a status toast.
fn reject_changeset(s: &mut DesktopState, id: ChangeSetId) {
    for msg in &mut s.assistant_messages {
        let Some(proposal) = msg.proposal.as_mut() else {
            continue;
        };
        if proposal.id == id && proposal.state == ChangeSetState::Proposed {
            let summary = proposal.summary.clone();
            proposal.state = ChangeSetState::Rejected;
            s.status_toast = Some(format!("Rejected: {summary}"));
            return;
        }
    }
}

/// Undoes the most recently applied ChangeSet through the op log and marks it `Undone`. When the
/// undo is refused or fails, the change set stays applied and on the history.
pub(crate) fn undo_last_change(s: &mut DesktopState) {
    let Some(cs) = s.applied_history.last().cloned() else {
        return;
    };
    let Some(cleared) = undo_recorded(s, &cs) else {
        return;
    };
    s.applied_history.pop();
    mark_undone(s, cs.id);
    sync_active_thread(s);
    s.status_toast_filter = None;
    s.status_toast = Some(with_undo_note(format!("Undone: {}", cs.summary), cleared));
}

/// Stages the chip's prompt in the composer and answers it straight away.
fn run_suggestion(s: &mut DesktopState, label: &str) {
    let prompt = SUGGESTIONS
        .iter()
        .find(|(l, _)| *l == label)
        .map_or(label, |(_, prompt)| *prompt);
    s.set_assistant_input(prompt);
    respond(s, Some(label));
    sync_active_thread(s);
}

/// Sends the docked composer's prompt: if editing an earlier user message, truncates from that
/// turn and re-runs; otherwise appends and answers, keeping the active thread in sync.
fn submit_prompt(s: &mut DesktopState) {
    let prompt = s.assistant_input.trim().to_string();
    if prompt.is_empty() {
        return;
    }
    if s.assistant_busy() {
        s.status_toast = Some("Still answering: press Stop first".to_string());
        return;
    }
    s.assistant_input.clear();
    s.assistant_edit = TextEdit::default();
    if let Some(edit_idx) = s.assistant_editing_index.take()
        && edit_idx < s.assistant_messages.len()
    {
        s.assistant_messages.truncate(edit_idx);
    }
    s.assistant_messages.push(AssistantMessage {
        role: "user".to_string(),
        content: prompt.clone(),
        proposal: None,
    });
    // With a chat model picked (Settings → AI Models → Task models) the model answers, using
    // the library actions as tools. With none, everything below is the built-in behaviour.
    if s.assistant_chat_target().is_some() {
        sync_active_thread(s);
        s.start_assistant_turn();
        sync_active_thread(s);
        return;
    }
    // Route built-in structured library intents through `respond` (rich counts + reversible
    // ChangeSet cards), and delegate every other natural-language / slash command to the full-app
    // `AppAction` control engine so the Assistant can drive ANY part of Suzaku!
    if let Some(label) = intent_label(&prompt) {
        respond(s, Some(label));
    } else {
        let actions = crate::app_control::parse_natural_language_actions(&prompt);
        if !actions.is_empty() {
            let mut summaries = Vec::new();
            for act in actions {
                let res = crate::app_control::apply_app_action(s, act);
                summaries.push(res.message);
            }
            s.assistant_messages.push(AssistantMessage {
                role: "assistant".to_string(),
                content: summaries.join(" · "),
                proposal: None,
            });
        } else {
            respond(s, None);
        }
    }
    sync_active_thread(s);
}

/// Maps a free-form prompt onto one of the library actions, or `None` when it asks for
/// something the assistant cannot do yet.
fn intent_label(prompt: &str) -> Option<&'static str> {
    let lower = prompt.to_lowercase();
    if lower.contains("duplicate") {
        Some("Find duplicates")
    } else if lower.contains("untagged") || lower.contains("no tag") {
        Some("Find untagged items")
    } else if lower.contains("format") || lower.contains("summar") {
        Some("Summarize library formats")
    } else if lower.contains("rate") || lower.contains('★') || lower.contains("star") {
        Some("Rate selected 4★")
    } else {
        None
    }
}

/// Runs the action behind `label` against the real library state and appends the assistant's
/// answer (with a ChangeSet proposal when the action edits items).
fn respond(s: &mut DesktopState, label: Option<&str>) {
    let (content, proposal) = local_answer(s, label);
    s.assistant_messages.push(AssistantMessage {
        role: "assistant".to_string(),
        content,
        proposal,
    });
}

/// The built-in (no model) answer for `label`: runs the library action against the live state
/// and returns the text plus a ChangeSet proposal when the action edits items. The model-backed
/// assistant exposes the same actions as tools.
pub(crate) fn local_answer(
    s: &mut DesktopState,
    label: Option<&str>,
) -> (String, Option<ChangeSet>) {
    match label {
        Some("Find untagged items") => {
            s.cancel_board_crop();
            s.active_view = crate::state::ActiveView::AllItems;
            s.active_folder = None;
            s.untagged_only = true;
            s.refresh_live_query();
            let shown = if s.live_library.is_some() {
                s.matching_items()
            } else {
                s.untagged_count
            };
            (
                format!("Showing {} without any tag.", count_phrase(shown, "item")),
                None,
            )
        }
        Some("Summarize library formats") => (format_summary(s), None),
        Some("Rate selected 4★") => rating_proposal(s, 4),
        Some("Find duplicates") => {
            s.open_duplicates_view();
            let groups = s.duplicate_groups.len() as u32;
            (
                format!(
                    "Found {} in the library.",
                    count_phrase(groups, "duplicate group")
                ),
                None,
            )
        }
        _ => (
            "I can find untagged items, check for duplicates, summarize formats, rate selected \
             items, or drive any part of Suzaku — try “open folder <name>”, “search <query>”, \
             “clear filters”, “sort by rating”, “switch to masonry”, “auto-tag”, “open loupe”, \
             “tag selected <tag>”, “open settings”, or “light theme”."
                .to_string(),
            None,
        ),
    }
}

/// `1 item` / `5 items`.
pub(crate) fn count_phrase(count: u32, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Per-extension counts of the items in the current view, most common first.
pub(crate) fn format_summary(s: &DesktopState) -> String {
    if s.store.is_empty() {
        return "There are no items in this view to summarize.".to_string();
    }
    let mut counts: Vec<(String, u32)> = Vec::new();
    // Formats are counted over the loaded rows (the resident chunks), never the whole snapshot.
    for item in s.store.resident() {
        let ext = if item.ext.is_empty() {
            "NO EXT".to_string()
        } else {
            item.ext.to_uppercase()
        };
        match counts.iter_mut().find(|(name, _)| *name == ext) {
            Some((_, n)) => *n += 1,
            None => counts.push((ext, 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let listed: Vec<String> = counts
        .iter()
        .take(6)
        .map(|(ext, n)| format!("{n} {ext}"))
        .collect();
    let more = counts.len().saturating_sub(6);
    let loaded: u32 = counts.iter().map(|(_, n)| *n).sum();
    let total = s.matching_items();
    // Formats are counted over the rows that are loaded right now; say so when that is a part.
    let scope = if loaded < total {
        format!(" (formats of the {} loaded)", loaded)
    } else {
        String::new()
    };
    format!(
        "This view holds {}{scope}: {}{}.",
        count_phrase(total, "item"),
        listed.join(", "),
        if more > 0 {
            format!(" and {more} more formats")
        } else {
            String::new()
        }
    )
}

/// Proposal that rates every selected item `rating`★, or a hint when nothing is selected.
pub(crate) fn rating_proposal(s: &DesktopState, rating: u8) -> (String, Option<ChangeSet>) {
    let mut ids: Vec<ItemId> = s.multi_selection.iter().copied().collect();
    if ids.is_empty() {
        ids.extend(s.selected_item);
    }
    ids.sort_by_key(|id| id.0);
    if ids.is_empty() {
        return (
            "Select one or more items first, then ask again.".to_string(),
            None,
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let proposal = ChangeSet {
        id: ChangeSetId(9000 + s.assistant_messages.len() as u64),
        summary: format!("Rate {} {rating}★", count_phrase(ids.len() as u32, "item")),
        actor: "assistant".to_string(),
        created_at_ms: now,
        state: ChangeSetState::Proposed,
        ops: ids
            .into_iter()
            .map(|item_id| ChangeOp::SetRating { item_id, rating })
            .collect(),
    };
    (
        format!("Ready to apply: {}.", proposal.summary),
        Some(proposal),
    )
}

/// The structured diff breakdown: one recessed row per op so the proposal reads as an explicit
/// desktop change table rather than a prose paragraph.
fn op_table(state: &DesktopState, cs: &ChangeSet, theme: &PhoenixTheme) -> El {
    col()
        .key(format!("changeset-{}-ops", cs.id.0))
        .w_full()
        .gap(3.0)
        .children(
            cs.ops
                .iter()
                .enumerate()
                .map(|(i, op)| op_row(state, cs.id, i, op, theme)),
        )
}

fn op_row(
    state: &DesktopState,
    id: ChangeSetId,
    index: usize,
    op: &ChangeOp,
    theme: &PhoenixTheme,
) -> El {
    row()
        .key(format!("changeset-{}-op-{index}", id.0))
        .w_full()
        .px(8.0)
        .py(5.0)
        .radius(4.0)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(
            text(op_detail(state, op))
                .key(format!("changeset-{}-op-{index}-text", id.0))
                .font(TYPE_MICRO)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        )
}

fn item_label(state: &DesktopState, id: ItemId) -> String {
    if let Some(detail) = state.selected_item_detail.as_ref().filter(|d| d.id == id) {
        return detail.name.clone();
    }
    state
        .store
        .get_by_id(id)
        .map(|item| item.name.clone())
        .unwrap_or_else(|| format!("item {}", id.0))
}

fn tag_label(state: &DesktopState, id: TagId) -> String {
    state
        .tag_catalog
        .get(&id)
        .map(|info| format!("“{}”", info.name))
        .unwrap_or_else(|| format!("tag #{}", id.0))
}

fn folder_label(state: &DesktopState, id: FolderId) -> String {
    state
        .folders
        .iter()
        .find(|f| f.id == id)
        .map(|f| format!("“{}”", f.name))
        .unwrap_or_else(|| format!("folder {}", id.0))
}

fn op_detail(state: &DesktopState, op: &ChangeOp) -> String {
    match op {
        ChangeOp::AddTag {
            item_id,
            tag_id,
            suggested,
            ..
        } => {
            let tag = tag_label(state, *tag_id);
            let item = item_label(state, *item_id);
            if *suggested {
                format!("Add {tag} to {item} · suggested")
            } else {
                format!("Add {tag} to {item}")
            }
        }
        ChangeOp::RemoveTag { item_id, tag_id } => {
            format!(
                "Remove {} from {}",
                tag_label(state, *tag_id),
                item_label(state, *item_id)
            )
        }
        ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
            format!(
                "Accept {} on {}",
                tag_label(state, *tag_id),
                item_label(state, *item_id)
            )
        }
        ChangeOp::AddToFolder { item_id, folder_id } => {
            format!(
                "Add {} to {}",
                item_label(state, *item_id),
                folder_label(state, *folder_id)
            )
        }
        ChangeOp::RemoveFromFolder { item_id, folder_id } => {
            format!(
                "Remove {} from {}",
                item_label(state, *item_id),
                folder_label(state, *folder_id)
            )
        }
        ChangeOp::SetRating { item_id, rating } => {
            format!("Rate {} · {rating}/5", item_label(state, *item_id))
        }
        ChangeOp::SetContentRating { item_id, rating } => format!(
            "Set {} content rating to {}",
            item_label(state, *item_id),
            rating.as_str()
        ),
        ChangeOp::SetFavourite { item_id, favourite } => {
            let item = item_label(state, *item_id);
            if *favourite {
                format!("Favorite {item}")
            } else {
                format!("Unfavorite {item}")
            }
        }
        ChangeOp::SetSeen { item_id, seen } => {
            let item = item_label(state, *item_id);
            if *seen {
                format!("Mark {item} as seen")
            } else {
                format!("Mark {item} as unseen")
            }
        }
        ChangeOp::SetAnnotation {
            item_id,
            annotation,
        } => {
            let item = item_label(state, *item_id);
            if annotation.is_some() {
                format!("Update annotation on {item}")
            } else {
                format!("Clear annotation on {item}")
            }
        }
        ChangeOp::RenameItem { item_id, name } => {
            format!("Rename {} to “{name}”", item_label(state, *item_id))
        }
        ChangeOp::MoveToTrash { item_id } => {
            format!("Move {} to trash", item_label(state, *item_id))
        }
        ChangeOp::RestoreFromTrash { item_id } => {
            format!("Restore {} from trash", item_label(state, *item_id))
        }
        ChangeOp::UpsertComment { comment } => {
            format!("Comment on {}", item_label(state, comment.item_id))
        }
        ChangeOp::DeleteComment { item_id, .. } => {
            format!("Remove a comment from {}", item_label(state, *item_id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{ContentRating, Provenance};
    use rune::{Env, Runtime};

    fn mock_changeset(id: u64, state: ChangeSetState) -> ChangeSet {
        ChangeSet {
            id: ChangeSetId(id),
            summary: "Mark favourites".to_string(),
            actor: "assistant".to_string(),
            created_at_ms: 1_700_000_000_000,
            state,
            ops: vec![
                ChangeOp::SetFavourite {
                    item_id: ItemId(1),
                    favourite: true,
                },
                ChangeOp::SetFavourite {
                    item_id: ItemId(2),
                    favourite: true,
                },
            ],
        }
    }

    fn destructive_changeset(id: u64) -> ChangeSet {
        ChangeSet {
            ops: vec![ChangeOp::MoveToTrash { item_id: ItemId(3) }],
            ..mock_changeset(id, ChangeSetState::Proposed)
        }
    }

    fn view(s: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        // Mirrors the shell, where the assistant is a fixed-width panel pinned to the window's
        // right edge rather than the whole window.
        row()
            .w_full()
            .h_full()
            .child(col().key("assistant-test-canvas").grow(1.0))
            .child(assistant_view(s, &PhoenixTheme::for_mode(s.dark), cx))
    }

    fn runtime(state: DesktopState) -> Runtime<DesktopState> {
        Runtime::new(
            state,
            view,
            (1440.0, 900.0),
            Env {
                system_dark: true,
                scale: 2.0,
            },
        )
    }

    fn click<S: 'static>(rt: &mut Runtime<S>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("no element keyed {key:?}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    /// Drawn rect `[x, y, w, h]` in points of the keyed element, as of the last frame.
    fn rect(rt: &Runtime<DesktopState>, key: &str) -> [f32; 4] {
        rt.presented(key)
            .unwrap_or_else(|| panic!("no presented element keyed {key:?}"))
            .0
    }

    /// Drawer edges in points: `[left, top, right, bottom]`.
    fn drawer_box(rt: &Runtime<DesktopState>) -> [f32; 4] {
        let [x, y, w, h] = rect(rt, "assistant");
        [x, y, x + w, y + h]
    }

    /// Left and right edges of the assistant drawer in points.
    fn drawer_edges(rt: &Runtime<DesktopState>) -> (f32, f32) {
        let [left, _, right, _] = drawer_box(rt);
        (left, right)
    }

    /// Every assistant element has to stay inside the fixed pane: the shell pins it to the
    /// window's right edge, so anything wider than 288pt is cut off rather than clipped by a
    /// scroll viewport.
    ///
    /// A stretched text element's `rect` is its box, not its glyphs, so text is checked
    /// separately against the width it actually laid out; that is what catches a missing wrap.
    /// Nothing in the pane truncates on purpose except the composer field, which elides a prompt
    /// that is longer than the single-line input.
    /// Paths are absolute, so descendants are matched against the pane's own resolved path.
    fn assert_every_child_inside_drawer(rt: &Runtime<DesktopState>) {
        let elements = rt.elements();
        let root = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("assistant"))
            .unwrap_or_else(|| panic!("no assistant pane presented"))
            .path
            .clone();
        let nested = format!("{root}/");
        let [left, _, right, _] = drawer_box(rt);
        for e in elements {
            if e.exiting || !(e.path == root || e.path.starts_with(&nested)) {
                continue;
            }
            assert!(
                e.rect[0] >= left - 0.5,
                "{} starts at {} left of the pane edge {left}",
                e.path,
                e.rect[0]
            );
            assert!(
                e.rect[0] + e.rect[2] <= right + 0.5,
                "{} ends at {} past the pane edge {right}",
                e.path,
                e.rect[0] + e.rect[2]
            );
            if let Some([text_width, _]) = e.text_size {
                assert!(
                    text_width <= e.rect[2] + 0.5,
                    "{} lays out {text_width}pt of text in a {}pt box",
                    e.path,
                    e.rect[2]
                );
                let composer_field = e
                    .key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("assistant-input"));
                assert!(!e.text_cut || composer_field, "{} clips its text", e.path);
            }
        }
    }

    /// The laid-out lines of the text keyed `key`, checking that it wraps instead of clipping.
    /// Width bounds come from [`assert_every_child_inside_drawer`], which also sees the layout
    /// width of text stretched inside a wider box.
    fn wrapped_lines(rt: &Runtime<DesktopState>, key: &str) -> usize {
        let e = text_element(rt, key);
        let height = e
            .text_size
            .unwrap_or_else(|| panic!("{key} has no laid-out text"))[1];
        let line_height = e
            .text_style
            .unwrap_or_else(|| panic!("{key} has no resolved text style"))
            .line_height;
        (height / line_height).round() as usize
    }

    /// The element keyed `key`, asserting it exists.
    fn text_element(rt: &Runtime<DesktopState>, key: &str) -> rune::ElementInfo {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element keyed {key:?}"))
    }

    /// Asserts the text keyed `key` wraps rather than clipping, without claiming a line count.
    fn assert_wraps(rt: &Runtime<DesktopState>, key: &str) {
        let e = text_element(rt, key);
        assert!(e.wrap, "{key} must wrap its text");
        assert!(!e.text_cut, "{key} must not clip its text");
    }

    /// Asserts a control centres the text it draws: the glyphs' centre sits on the control's
    /// content-box centre line, within half a point.
    ///
    /// Glyphs draw at the top of a text element's box, so a box stretched by `justify_center()`
    /// alone hides top-aligned text: the label must hug its laid-out line box *and* that box
    /// must be centred.
    fn assert_text_centred(rt: &Runtime<DesktopState>, key: &str) {
        let control = text_element(rt, key);
        let prefix = format!("{}/", control.path);
        let label = rt
            .elements()
            .into_iter()
            .find(|e| !e.exiting && e.path.starts_with(&prefix) && e.text_size.is_some())
            .unwrap_or_else(|| panic!("{key} draws no text child"));
        let text_height = label
            .text_size
            .unwrap_or_else(|| panic!("{key} label has no laid-out text"))[1];
        assert!(
            (label.rect[3] - text_height).abs() <= 0.5,
            "{key} stretches its {text_height}pt label to a {}pt box",
            label.rect[3]
        );
        let content_top = control.rect[1] + control.inset[1];
        let content_height = control.rect[3] - control.inset[1] - control.inset[3];
        let control_centre = content_top + content_height / 2.0;
        let glyph_centre = label.rect[1] + label.inset[1] + text_height / 2.0;
        assert!(
            (glyph_centre - control_centre).abs() <= 0.5,
            "{key} draws its label at {glyph_centre} in a {content_height}pt box centred on \
             {control_centre}"
        );
    }

    /// Steps frames until entrance and resize springs settle, so geometry reads end-state boxes.
    fn settle(rt: &mut Runtime<DesktopState>) {
        for _ in 0..120 {
            rt.frame(1.0 / 60.0);
        }
    }

    /// A desktop state on a freshly seeded live library (items 1–7, folders 1–9; see
    /// `seeded_library`). Remove the returned directory when done.
    fn live_desktop(tag: &str) -> (DesktopState, std::path::PathBuf) {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let state = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            active_view: crate::state::ActiveView::AllItems,
            ..DesktopState::default()
        };
        (state, dir)
    }

    /// The favourite flag of item `id` as stored in the live library.
    fn favourite_in_db(s: &DesktopState, id: u32) -> bool {
        let lib = s.live_library.as_ref().expect("live library");
        lib.item_edit_states(&[ItemId(id)])[&ItemId(id)].favourite
    }

    fn proposal_state(s: &DesktopState, index: usize) -> ChangeSetState {
        s.assistant_messages[index]
            .proposal
            .as_ref()
            .expect("proposal")
            .state
    }

    #[test]
    fn renders_proposed_changeset_card_with_apply_and_reject() {
        let state = DesktopState {
            assistant_open: true,
            assistant_messages: vec![AssistantMessage {
                role: "assistant".to_string(),
                content: "Here is a proposed change.".to_string(),
                proposal: Some(mock_changeset(7, ChangeSetState::Proposed)),
            }],
            ..DesktopState::default()
        };

        let mut rt = runtime(state);
        rt.frame(0.0);

        assert!(rt.presented("assistant").is_some());
        assert!(rt.presented("msg-0").is_some());
        assert!(rt.presented("changeset-7").is_some());
        assert!(rt.presented("changeset-7-apply").is_some());
        assert!(rt.presented("changeset-7-reject").is_some());
        // No undo action before anything is applied.
        assert!(rt.presented("assistant-undo").is_none());
        // A safe ChangeSet shows no destructive warning badge.
        assert!(rt.presented("changeset-7-destructive").is_none());
    }

    #[test]
    fn renders_destructive_op_warning_badge() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Watch out.".to_string(),
            proposal: Some(destructive_changeset(8)),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);

        assert!(rt.presented("changeset-8").is_some());
        let badge = rt
            .presented("changeset-8-destructive")
            .expect("destructive badge shown");
        assert!(badge.0[2] > 0.0);
        assert_wraps(&rt, "changeset-8-destructive-text");
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn clicking_apply_moves_changeset_to_applied_and_pushes_history() {
        let (mut state, dir) = live_desktop("assistant-apply");
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(mock_changeset(9, ChangeSetState::Proposed)),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-9-apply");

        let message = &rt.state.assistant_messages[0];
        assert_eq!(
            message.proposal.as_ref().unwrap().state,
            ChangeSetState::Applied
        );
        assert_eq!(rt.state.applied_history.len(), 1);
        assert_eq!(rt.state.applied_history[0].state, ChangeSetState::Applied);
        // Recorded under a fresh op-log id, shared by the card and the history entry.
        let recorded = rt.state.applied_history[0].id;
        assert_ne!(recorded, ChangeSetId(9));
        assert_eq!(message.proposal.as_ref().unwrap().id, recorded);
        assert!(favourite_in_db(&rt.state, 1) && favourite_in_db(&rt.state, 2));
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Applied: Mark favourites")
        );
        assert!(rt.state.status_toast_offers_undo());

        // Applied cards drop the Apply/Reject actions but keep the state badge; step past the
        // removal's exit transition (Rune animates removed children out by default).
        for _ in 0..240 {
            if rt.presented("changeset-9-apply").is_none() {
                break;
            }
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.presented("changeset-9-apply").is_none());
        assert!(rt.presented("changeset-9-reject").is_none());
        assert!(rt.presented("assistant-undo").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clicking_reject_marks_changeset_rejected_without_history() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(mock_changeset(10, ChangeSetState::Proposed)),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-10-reject");

        assert_eq!(
            rt.state.assistant_messages[0]
                .proposal
                .as_ref()
                .unwrap()
                .state,
            ChangeSetState::Rejected
        );
        assert!(rt.state.applied_history.is_empty());
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Rejected: Mark favourites")
        );
        assert!(rt.presented("assistant-undo").is_none());
    }

    #[test]
    fn clicking_undo_reverts_last_applied_changeset_to_undone() {
        let (mut state, dir) = live_desktop("assistant-undo");
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(mock_changeset(11, ChangeSetState::Proposed)),
        });
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "A second proposal.".to_string(),
            proposal: Some(mock_changeset(12, ChangeSetState::Proposed)),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-11-apply");
        click(&mut rt, "changeset-12-apply");
        assert_eq!(rt.state.applied_history.len(), 2);

        click(&mut rt, "assistant-undo");

        assert_eq!(rt.state.applied_history.len(), 1);
        assert_eq!(
            Some(rt.state.applied_history[0].id),
            rt.state.assistant_messages[0]
                .proposal
                .as_ref()
                .map(|p| p.id)
        );
        assert_eq!(
            rt.state.assistant_messages[1]
                .proposal
                .as_ref()
                .unwrap()
                .state,
            ChangeSetState::Undone
        );
        assert_eq!(
            rt.state.assistant_messages[0]
                .proposal
                .as_ref()
                .unwrap()
                .state,
            ChangeSetState::Applied
        );
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Undone: Mark favourites")
        );
        // The first change set is still applied in the library.
        assert!(favourite_in_db(&rt.state, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A window-list row with the given extension and rating.
    fn summary(id: u32, ext: &str, rating: u8) -> phoenix_protocol::ItemSummary {
        phoenix_protocol::ItemSummary {
            id: ItemId(id),
            name: format!("item-{id}"),
            ext: ext.to_string(),
            kind: phoenix_core::MediaKind::Image,
            size_bytes: 1024,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            rating,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: true,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    #[test]
    fn suggestion_chips_are_generic_and_brand_free() {
        let labels: Vec<&str> = SUGGESTIONS.iter().map(|(label, _)| *label).collect();
        assert_eq!(
            labels,
            [
                "Find untagged items",
                "Summarize library formats",
                "Rate selected 4★",
                "Find duplicates"
            ]
        );
        for (label, prompt) in SUGGESTIONS {
            for text in [label, prompt] {
                let lower = text.to_lowercase();
                assert!(
                    !lower.contains("phoenix")
                        && !lower.contains("creator")
                        && !lower.contains("eagle"),
                    "{text:?} leaks old branding or cosplay vocabulary"
                );
            }
        }
        assert!(PROMPT_PLACEHOLDER.contains("Suzaku"));
        assert!(EMPTY_HINT.contains("Suzaku"));
    }

    #[test]
    fn summarize_chip_stages_prompt_and_answers_from_the_real_window() {
        let state = DesktopState {
            store: crate::item_store::ItemStore::from_items(vec![
                summary(1, "jpg", 0),
                summary(2, "jpg", 0),
                summary(3, "pdf", 0),
            ]),
            ..DesktopState::default()
        };
        let mut rt = runtime(state);
        rt.frame(0.0);
        // The composer is empty until a prompt is staged.
        assert!(rt.state.assistant_edit.text.is_empty());
        click(&mut rt, "assistant-chip-1");

        assert_eq!(rt.state.assistant_input, "Summarize library formats");
        assert_eq!(rt.state.assistant_messages.len(), 1);
        let reply = &rt.state.assistant_messages[0];
        assert_eq!(reply.role, "assistant");
        assert_eq!(reply.content, "This view holds 3 items: 2 JPG, 1 PDF.");
        assert!(reply.proposal.is_none(), "a summary edits nothing");
        // The staged prompt now fills the docked composer field's text model.
        assert_eq!(rt.state.assistant_edit.text, "Summarize library formats");
    }

    #[test]
    fn rate_selected_chip_proposes_applies_and_undoes_real_ratings() {
        let (mut state, dir) = live_desktop("assistant-rate");
        {
            let lib = state.live_library.as_ref().unwrap();
            lib.set_rating(ItemId(1), 2).unwrap();
            lib.set_rating(ItemId(3), 1).unwrap();
        }
        state.refresh_live_query();
        let ratings = |s: &DesktopState| -> Vec<u8> {
            (1..=3)
                .map(|id| s.store.get_by_id(ItemId(id)).expect("resident row").rating)
                .collect()
        };
        assert_eq!(ratings(&state), [2, 0, 1]);
        state.multi_selection = [ItemId(1), ItemId(2)].into_iter().collect();
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "assistant-chip-2");

        let proposal = rt.state.assistant_messages[0]
            .proposal
            .clone()
            .expect("rating the selection is a proposal");
        assert_eq!(proposal.state, ChangeSetState::Proposed);
        assert_eq!(proposal.summary, "Rate 2 items 4★");
        assert_eq!(proposal.ops.len(), 2);
        assert!(!proposal.has_destructive_ops());

        click(&mut rt, "changeset-9000-apply");
        assert_eq!(
            ratings(&rt.state),
            [4, 4, 1],
            "only the selected items are rated"
        );

        undo_last_change(&mut rt.state);
        assert_eq!(
            ratings(&rt.state),
            [2, 0, 1],
            "undo restores the previous ratings"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rate_selected_without_a_selection_asks_for_one() {
        let mut state = DesktopState::default();
        run_suggestion(&mut state, "Rate selected 4★");
        let reply = &state.assistant_messages[0];
        assert_eq!(
            reply.content,
            "Select one or more items first, then ask again."
        );
        assert!(reply.proposal.is_none());
    }

    #[test]
    fn composer_submit_appends_the_prompt_and_clears_the_field() {
        let mut state = DesktopState::default();
        state.set_assistant_input("Find duplicate files");
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert_eq!(rt.state.assistant_edit.text, "Find duplicate files");

        click(&mut rt, "assistant-send");

        assert!(rt.state.assistant_input.is_empty());
        assert_eq!(rt.state.assistant_messages.len(), 2);
        assert_eq!(rt.state.assistant_messages[0].role, "user");
        assert_eq!(
            rt.state.assistant_messages[0].content,
            "Find duplicate files"
        );
        assert_eq!(rt.state.assistant_messages[1].role, "assistant");
        assert_eq!(
            rt.state.assistant_messages[1].content,
            "Found 0 duplicate groups in the library."
        );
        assert_eq!(rt.state.active_view, crate::state::ActiveView::Duplicates);
        // The field is empty again (it shows its placeholder) once the prompt is sent.
        assert!(rt.state.assistant_edit.text.is_empty());
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn unknown_prompt_lists_what_the_assistant_can_do() {
        let mut state = DesktopState {
            assistant_input: "make coffee".to_string(),
            ..DesktopState::default()
        };
        submit_prompt(&mut state);
        assert!(
            state.assistant_messages[1]
                .content
                .starts_with("I can find untagged items")
        );
        assert!(state.assistant_messages[1].proposal.is_none());
    }

    #[test]
    fn composer_text_is_vertically_centred_in_its_field() {
        let mut rt = runtime(DesktopState::default());
        rt.frame(0.0);
        settle(&mut rt);
        let field = rect(&rt, "assistant-input");
        let input = rect(&rt, "assistant-input-field");
        let field_mid = field[1] + field[3] / 2.0;
        let input_mid = input[1] + input[3] / 2.0;
        assert!(
            (field_mid - input_mid).abs() <= 0.5,
            "the prompt input sits {:.2}pt off the field's centre line",
            input_mid - field_mid
        );
    }

    fn type_text(rt: &mut Runtime<DesktopState>, text: &str) {
        for ch in text.chars() {
            rt.key(rune::KeyEvent {
                key: rune::Key::Text(ch.to_string()),
                mods: rune::Mods::default(),
            });
            rt.frame(0.0);
        }
    }

    fn press_enter(rt: &mut Runtime<DesktopState>) {
        rt.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::default(),
        });
        rt.frame(0.0);
    }

    #[test]
    fn typing_a_custom_prompt_and_pressing_enter_sends_it() {
        let mut rt = runtime(DesktopState::default());
        rt.frame(0.0);
        click(&mut rt, "assistant-input-field");
        type_text(&mut rt, "find duplicate files");
        assert_eq!(rt.state.assistant_input, "find duplicate files");
        assert_eq!(rt.state.assistant_edit.text, "find duplicate files");

        press_enter(&mut rt);
        assert!(rt.state.assistant_input.is_empty());
        assert!(rt.state.assistant_edit.text.is_empty());
        assert_eq!(rt.state.assistant_messages.len(), 2);
        assert_eq!(rt.state.assistant_messages[0].role, "user");
        assert_eq!(
            rt.state.assistant_messages[0].content,
            "find duplicate files"
        );
        assert_eq!(rt.state.active_view, crate::state::ActiveView::Duplicates);
    }

    #[test]
    fn typing_a_custom_prompt_and_clicking_send_sends_it() {
        let mut rt = runtime(DesktopState::default());
        rt.frame(0.0);
        click(&mut rt, "assistant-input-field");
        type_text(&mut rt, "make coffee");
        click(&mut rt, "assistant-send");
        assert_eq!(rt.state.assistant_messages[0].content, "make coffee");
        assert!(
            rt.state.assistant_messages[1]
                .content
                .starts_with("I can find untagged items")
        );
        assert!(rt.state.assistant_edit.text.is_empty());
    }

    #[test]
    fn header_clears_the_caption_buttons_and_drags_the_window() {
        const CAPTION: f32 = 138.0;
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = CAPTION;
        insets.height = TOOLBAR_HEIGHT;
        let mut rt = runtime(DesktopState {
            assistant_open: true,
            ..DesktopState::default()
        });
        rt.set_chrome_insets(insets);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let window_w = 1440.0;
        let close = rect(&rt, "assistant-close");
        // When OS caption buttons occupy top-right, Close sits flush-right in the sub-toolbar
        // directly below the 44pt titlebar (never overlapping caption buttons or floating mid-header).
        assert!(
            close[1] >= TOOLBAR_HEIGHT - 0.5,
            "Close sits at y={}, inside the caption band (0..{TOOLBAR_HEIGHT})",
            close[1]
        );
        assert!(
            close[0] + close[2] >= window_w - 24.0,
            "Close should align flush right (right edge {}), not float mid-header",
            close[0] + close[2]
        );

        let (x, y) = rt.find("assistant-title").expect("title");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        if cfg!(all(unix, not(target_os = "macos"))) {
            rt.pointer_move(x + 10.0, y);
        }
        assert_eq!(rt.take_titlebar_action(), Some(rune::TitlebarAction::Drag));
        rt.pointer_up(x, y);
        rt.frame(0.0);

        let (x, y) = rt.find("assistant-close").expect("close");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        assert_eq!(rt.take_titlebar_action(), None, "Close keeps its press");
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(!rt.state.assistant_open);
    }

    #[test]
    fn empty_prompt_is_not_submitted() {
        let mut state = DesktopState::default();
        state.set_assistant_input("   ");
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "assistant-send");

        assert!(rt.state.assistant_messages.is_empty());
    }

    const LONG_MESSAGE: &str = "Three near-duplicate pairs are spread across the Studio and Archive \
collections. Applying this proposal keeps the highest-rated copy of each pair, merges its tags, \
folders and annotations into that copy, and moves the remaining duplicates to the trash so nothing \
is dropped without a record in the history panel.";

    #[test]
    fn long_message_wraps_inside_the_transcript_column() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: LONG_MESSAGE.to_string(),
            proposal: None,
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);

        let lines = wrapped_lines(&rt, "msg-0-text");
        assert!(
            lines >= 3,
            "a {}-character message must wrap onto several lines, laid out {lines}",
            LONG_MESSAGE.len()
        );

        let (left, right) = drawer_edges(&rt);
        assert!(
            (right - left - DRAWER_WIDTH).abs() <= 0.5,
            "the pane keeps its fixed width (got {})",
            right - left
        );
        // The composer is the pane's bottom edge: quick actions sit above it, not on it.
        let [_, _, _, bottom] = drawer_box(&rt);
        let composer = rect(&rt, "assistant-composer");
        assert!(
            (composer[1] + composer[3] - bottom).abs() <= 0.5,
            "the composer ends at {} instead of the pane's bottom edge {bottom}",
            composer[1] + composer[3]
        );
        assert!(
            (composer[3] - COMPOSER_HEIGHT).abs() <= 0.5,
            "the composer is {}pt tall, expected {COMPOSER_HEIGHT}pt",
            composer[3]
        );
        let suggestions = rect(&rt, "assistant-suggestions");
        assert!(
            suggestions[1] + suggestions[3] <= composer[1] + 0.5,
            "the quick actions end at {} below the composer at {}",
            suggestions[1] + suggestions[3],
            composer[1]
        );
        let [x, _, w, _] = rect(&rt, "msg-0-text");
        assert!(
            x >= left + DRAWER_PADDING - 0.5 && x + w <= right - DRAWER_PADDING + 0.5,
            "message text [{x}, {}] leaves the {CONTENT_WIDTH}pt column",
            x + w
        );
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn undo_control_and_header_stay_inside_the_drawer() {
        let (mut state, dir) = live_desktop("assistant-undo-layout");
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: LONG_MESSAGE.to_string(),
            proposal: Some(mock_changeset(21, ChangeSetState::Proposed)),
        });
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "A second proposal.".to_string(),
            proposal: Some(mock_changeset(22, ChangeSetState::Proposed)),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-21-apply");
        click(&mut rt, "changeset-22-apply");
        settle(&mut rt);

        let undo = rt
            .presented("assistant-undo")
            .expect("undo control appears once a change is applied")
            .0;
        let (left, right) = drawer_edges(&rt);
        assert!(
            undo[0] >= left + DRAWER_PADDING - 0.5,
            "undo control starts at {} left of the drawer's content edge",
            undo[0]
        );
        assert!(
            undo[0] + undo[2] <= right - DRAWER_PADDING + 0.5,
            "undo control ends at {} past the drawer's content edge {}",
            undo[0] + undo[2],
            right - DRAWER_PADDING
        );

        // The title gives up width before the undo control, so the two never overlap.
        let title = rect(&rt, "assistant-title");
        assert!(
            title[0] + title[2] <= undo[0] + 0.5,
            "title ends at {} under the undo control at {}",
            title[0] + title[2],
            undo[0]
        );
        assert_every_child_inside_drawer(&rt);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn long_changeset_summary_wraps_beside_its_state_badge() {
        let mut changeset = mock_changeset(31, ChangeSetState::Proposed);
        changeset.summary = "Consolidate every imported collection created before the migration \
into six creator collections, keeping each item's rating, tags and annotations while merging the \
duplicate sets and their saved searches"
            .to_string();
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(changeset),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);

        assert!(
            wrapped_lines(&rt, "changeset-31-summary") >= 2,
            "a long proposal summary must wrap rather than push its badge out"
        );
        let [sx, _, sw, _] = rect(&rt, "changeset-31-summary");
        let [bx, _, bw, _] = rect(&rt, "changeset-31-state");
        assert!(
            sx + sw <= bx + 0.5,
            "summary ends at {} under the state badge at {bx}",
            sx + sw
        );
        let (left, right) = drawer_edges(&rt);
        assert!(
            bx + bw <= right - DRAWER_PADDING + 0.5 && bx >= left,
            "state badge [{bx}, {}] leaves the drawer",
            bx + bw
        );
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn unbreakable_message_token_wraps_instead_of_running_past_the_drawer() {
        // Eagle file names can be one long unbroken run: only breaking inside a word keeps
        // them inside the drawer.
        let name =
            "studio_scans_2024_eagle_import_batch_07_retouched_final_version_approved_reviewed";
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: format!("Found 1 duplicate of {name}.jpg to merge."),
            proposal: None,
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);

        assert!(
            wrapped_lines(&rt, "msg-0-text") >= 2,
            "an unbreakable file name must break inside the word rather than overflow"
        );
        assert_every_child_inside_drawer(&rt);
    }

    fn op_variety_changeset(id: u64) -> ChangeSet {
        let provenance = Provenance {
            source: "offline-preview".to_string(),
            updated_at_ms: 1_700_000_000_000,
            confidence_bps: None,
        };
        ChangeSet {
            id: ChangeSetId(id),
            summary: "Reshape the library".to_string(),
            actor: "assistant".to_string(),
            created_at_ms: 1_700_000_000_000,
            state: ChangeSetState::Proposed,
            ops: vec![
                ChangeOp::AddTag {
                    item_id: ItemId(1),
                    tag_id: TagId(1),
                    suggested: false,
                    provenance,
                },
                ChangeOp::RemoveTag {
                    item_id: ItemId(2),
                    tag_id: TagId(2),
                },
                ChangeOp::AcceptSuggestedTag {
                    item_id: ItemId(3),
                    tag_id: TagId(3),
                },
                ChangeOp::AddToFolder {
                    item_id: ItemId(4),
                    folder_id: FolderId(1),
                },
                ChangeOp::RemoveFromFolder {
                    item_id: ItemId(5),
                    folder_id: FolderId(2),
                },
                ChangeOp::SetRating {
                    item_id: ItemId(6),
                    rating: 4,
                },
                ChangeOp::SetFavourite {
                    item_id: ItemId(7),
                    favourite: true,
                },
                ChangeOp::SetSeen {
                    item_id: ItemId(8),
                    seen: true,
                },
            ],
        }
    }

    #[test]
    fn every_change_op_gets_its_own_structured_row_inside_the_card() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(op_variety_changeset(51)),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);

        let [cx, _, cw, _] = rect(&rt, "changeset-51");
        for i in 0..8 {
            let key = format!("changeset-51-op-{i}");
            let op = rt
                .presented(&key)
                .unwrap_or_else(|| panic!("op {i} has no structured row"))
                .0;
            assert!(
                op[0] >= cx && op[0] + op[2] <= cx + cw + 0.5,
                "op row {i} [{}, {}] leaves the card [{cx}, {}]",
                op[0],
                op[0] + op[2],
                cx + cw
            );
            // One recessed block per op, so the diff reads as a table rather than prose.
            let expected = 2.0 * 5.0 + 11.0 * 1.25;
            assert!(
                (op[3] - expected).abs() <= 1.0,
                "op row {i} is {}pt tall, expected a compact 5+11+5 block",
                op[3]
            );
            assert_wraps(&rt, &format!("{key}-text"));
        }
        assert!(rt.presented("changeset-51-op-8").is_none());
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn long_transcript_scrolls_instead_of_pushing_the_composer_out() {
        let mut state = DesktopState::default();
        for _ in 0..12 {
            state.assistant_messages.push(AssistantMessage {
                role: "assistant".to_string(),
                content: LONG_MESSAGE.to_string(),
                proposal: None,
            });
        }

        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);

        let [_, top, _, bottom] = drawer_box(&rt);
        let transcript = rect(&rt, "assistant-transcript");
        let suggestions = rect(&rt, "assistant-suggestions");
        let composer = rect(&rt, "assistant-composer");
        assert!(
            transcript[1] >= top + HEADER_HEIGHT - 0.5,
            "the transcript starts at {} above the header's bottom edge",
            transcript[1]
        );
        assert!(
            transcript[1] + transcript[3] <= suggestions[1] + 0.5,
            "the transcript ends at {} below the quick-action strip at {}",
            transcript[1] + transcript[3],
            suggestions[1]
        );
        assert!(
            suggestions[1] + suggestions[3] <= composer[1] + 0.5,
            "a long transcript pushed the quick actions to {} below the composer at {}",
            suggestions[1] + suggestions[3],
            composer[1]
        );
        assert!(
            (composer[1] + composer[3] - bottom).abs() <= 0.5,
            "the composer left the pane's bottom edge: {} vs {bottom}",
            composer[1] + composer[3]
        );
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn unbreakable_summary_token_wraps_inside_the_card() {
        let mut changeset = mock_changeset(71, ChangeSetState::Proposed);
        changeset.summary = "Rename every item to \
studio_scans_2024_eagle_import_batch_07_retouched_final_version_approved_reviewed"
            .to_string();
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(changeset),
        });

        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);

        assert!(
            wrapped_lines(&rt, "changeset-71-summary") >= 2,
            "an unbreakable file name in a summary must break inside the word"
        );
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn undo_reverts_every_proposal_sharing_the_change_set_id() {
        let (mut state, dir) = live_desktop("assistant-shared-id");
        let (recorded, _) = state
            .live_library
            .as_ref()
            .unwrap()
            .apply_change_set(&mock_changeset(61, ChangeSetState::Proposed))
            .expect("apply");
        for _ in 0..2 {
            state.assistant_messages.push(AssistantMessage {
                role: "assistant".to_string(),
                content: "Duplicate proposal.".to_string(),
                proposal: Some(recorded.clone()),
            });
        }
        state.applied_history.push(recorded);

        undo_last_change(&mut state);

        assert!(state.applied_history.is_empty());
        assert!(!favourite_in_db(&state, 1));
        for (i, msg) in state.assistant_messages.iter().enumerate() {
            assert_eq!(
                msg.proposal.as_ref().unwrap().state,
                ChangeSetState::Undone,
                "proposal {i} sharing the id must be reverted"
            );
        }
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Undone: Mark favourites")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_state_and_quick_action_chips_fit_inside_the_pane() {
        let mut rt = runtime(DesktopState::default());
        rt.frame(0.0);
        settle(&mut rt);

        // The empty state is one concise instruction, not a paragraph of filler.
        let empty = text_element(&rt, "assistant-empty-text");
        assert_eq!(empty.text.as_deref(), Some(EMPTY_HINT));
        assert!(!empty.text_cut, "the empty-state sentence must not clip");
        assert!(
            wrapped_lines(&rt, "assistant-empty-text") <= 2,
            "the empty-state sentence must stay a compact hint"
        );

        let (left, right) = drawer_edges(&rt);
        let suggestions = rect(&rt, "assistant-suggestions");
        let composer = rect(&rt, "assistant-composer");
        assert!(
            suggestions[1] + suggestions[3] <= composer[1] + 0.5,
            "the quick-action strip ends at {} below the composer at {}",
            suggestions[1] + suggestions[3],
            composer[1]
        );
        assert!(
            (1..=3).any(|rows| {
                let rows = rows as f32;
                (suggestions[3] - (6.0 * 2.0 + rows * 22.0 + (rows - 1.0) * 5.0)).abs() <= 1.0
            }),
            "the quick-action strip is {}pt tall: not 1-3 rows of 22pt chips with 6pt padding",
            suggestions[3]
        );
        for i in 0..SUGGESTIONS.len() {
            let chip = rect(&rt, &format!("assistant-chip-{i}"));
            assert!(
                chip[0] >= left + 10.0 - 0.5 && chip[0] + chip[2] <= right - 10.0 + 0.5,
                "chip {i} [{}, {}] leaves the quick-action strip",
                chip[0],
                chip[0] + chip[2]
            );
            assert!(
                (chip[3] - 22.0).abs() <= 0.5,
                "chip {i} is {}pt tall, expected a crisp 22pt desktop chip",
                chip[3]
            );
            assert!(chip[2] <= CONTENT_WIDTH + 0.5);
            assert_wraps(&rt, &format!("assistant-chip-{i}-label"));
        }
        assert_every_child_inside_drawer(&rt);
    }

    /// The pane's header shares the main toolbar's 40pt line, the state badge is a compact 18pt
    /// tag rather than a stretched oval, and every control centres its label on its own centre
    /// line (the off-centre Apply/Reject bug).
    #[test]
    fn docked_header_badge_and_controls_centre_their_labels() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(mock_changeset(81, ChangeSetState::Proposed)),
        });
        state
            .applied_history
            .push(mock_changeset(80, ChangeSetState::Applied));

        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);

        let header = rect(&rt, "assistant-header");
        assert!(
            (header[3] - HEADER_HEIGHT).abs() <= 0.5,
            "the header is {}pt tall, expected {HEADER_HEIGHT}pt",
            header[3]
        );
        assert!(
            (header[3] - TOOLBAR_HEIGHT).abs() <= 0.5,
            "the header must align to the global {TOOLBAR_HEIGHT}pt toolbar line"
        );
        let badge = rect(&rt, "changeset-81-state");
        assert!(
            (badge[3] - 18.0).abs() <= 0.5,
            "the state badge is {}pt tall, expected a compact 18pt tag",
            badge[3]
        );

        for key in [
            "changeset-81-apply",
            "changeset-81-reject",
            "changeset-81-state",
            "assistant-chip-0",
            "assistant-undo",
        ] {
            assert_text_centred(&rt, key);
        }
        assert_every_child_inside_drawer(&rt);
    }

    /// The pane is a real docked split pane: flush to the window's right edge, no radius, no
    /// shadow, and a composer pinned to the bottom hairline.
    #[test]
    fn pane_is_a_flush_docked_split_pane() {
        let mut rt = runtime(DesktopState::default());
        rt.frame(0.0);
        settle(&mut rt);

        let [x, y, w, h] = rect(&rt, "assistant");
        assert!((x + w - 1440.0).abs() <= 0.5, "the pane is not flush right");
        assert!((y - 0.0).abs() <= 0.5, "the pane does not start at the top");
        assert!((w - DRAWER_WIDTH).abs() <= 0.5, "pane width {w}");
        assert!((h - 900.0).abs() <= 0.5, "pane height {h}");

        let close = rect(&rt, "assistant-close");
        assert!(
            (close[2] - 26.0).abs() <= 0.5 && (close[3] - 26.0).abs() <= 0.5,
            "the close control is {}×{}, expected a crisp 26×26",
            close[2],
            close[3]
        );
        let send = rect(&rt, "assistant-send");
        assert!(
            (send[2] - 26.0).abs() <= 0.5 && (send[3] - 26.0).abs() <= 0.5,
            "the send control is {}×{}, expected a crisp 26×26",
            send[2],
            send[3]
        );
        let input = rect(&rt, "assistant-input");
        assert!(
            (input[3] - 26.0).abs() <= 0.5,
            "the composer field is {}pt tall, expected 26pt",
            input[3]
        );
        assert_every_child_inside_drawer(&rt);
    }

    #[test]
    fn counts_read_as_natural_english() {
        assert_eq!(counts_line(1, 1), "1 item · 1 change");
        assert_eq!(counts_line(3, 4), "3 items · 4 changes");
        assert_eq!(
            count_label(1, "move to trash", "moves to trash"),
            "1 move to trash"
        );
        assert_eq!(
            count_label(2, "move to trash", "moves to trash"),
            "2 moves to trash"
        );
    }

    #[test]
    fn badges_clear_wcag_aa_in_both_themes() {
        use crate::theme::{composite_over, contrast_ratio};

        for (mode, theme) in [
            ("dark", PhoenixTheme::for_mode(true)),
            ("light", PhoenixTheme::for_mode(false)),
        ] {
            for state in [
                ChangeSetState::Proposed,
                ChangeSetState::Applied,
                ChangeSetState::Undone,
                ChangeSetState::Rejected,
            ] {
                let (ink, fill) = state_badge_colors(state, &theme);
                let bg = composite_over(fill, theme.card);
                let ratio = contrast_ratio(ink, bg);
                assert!(
                    ratio >= 4.5,
                    "{mode} {state:?} badge contrast {ratio:.2}:1 is below 4.5:1"
                );
            }
            let (ink, fill, _) = destructive_badge_colors(&theme);
            let bg = composite_over(fill, theme.card);
            let ratio = contrast_ratio(ink, bg);
            assert!(
                ratio >= 4.5,
                "{mode} destructive badge contrast {ratio:.2}:1 is below 4.5:1"
            );
        }
    }

    #[test]
    fn the_format_summary_says_when_it_covers_only_the_loaded_rows() {
        let mut state = DesktopState::default();
        state.store.install_snapshot(
            std::sync::Arc::new(crate::item_store::QuerySnapshot::new(
                (1..=1_000).collect(),
                Vec::new(),
            )),
            true,
            0,
        );
        let rows = (1..=256)
            .map(|id| {
                let mut row = summary(id, if id % 2 == 0 { "jpg" } else { "png" }, 0);
                row.id = phoenix_core::ItemId(id);
                Some(row)
            })
            .collect();
        state.store.insert_chunk(
            0,
            crate::item_store::Hydrated {
                items: rows,
                media_paths: std::collections::HashMap::new(),
            },
        );
        let text = format_summary(&state);
        assert!(
            text.starts_with("This view holds 1000 items (formats of the 256 loaded): "),
            "{text}"
        );
        assert!(
            text.contains("128 JPG") && text.contains("128 PNG"),
            "{text}"
        );
    }

    fn proposal_message(cs: ChangeSet) -> AssistantMessage {
        AssistantMessage {
            role: "assistant".to_string(),
            content: "Here is a proposed change.".to_string(),
            proposal: Some(cs),
        }
    }

    fn user_message(text: &str) -> AssistantMessage {
        AssistantMessage {
            role: "user".to_string(),
            content: text.to_string(),
            proposal: None,
        }
    }

    #[test]
    fn read_only_mode_blocks_apply_and_leaves_the_proposal_proposed() {
        let (mut state, dir) = live_desktop("assistant-read-only");
        state.prefs.read_only_mode = true;
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                31,
                ChangeSetState::Proposed,
            )));
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-31-apply");

        assert_eq!(proposal_state(&rt.state, 0), ChangeSetState::Proposed);
        assert!(rt.state.applied_history.is_empty());
        assert!(!favourite_in_db(&rt.state, 1), "nothing was written");
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.starts_with("Read-only mode is on")),
            "{:?}",
            rt.state.status_toast
        );
        assert!(rt.presented("changeset-31-apply").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_running_action_blocks_apply_and_undo() {
        let (mut state, dir) = live_desktop("assistant-action-running");
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                41,
                ChangeSetState::Proposed,
            )));
        state.actions.worker_in_flight = true;
        apply_changeset(&mut state, ChangeSetId(41));

        assert_eq!(proposal_state(&state, 0), ChangeSetState::Proposed);
        assert!(state.applied_history.is_empty());
        assert!(!favourite_in_db(&state, 1), "nothing was written");
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Action is running")),
            "{:?}",
            state.status_toast
        );

        state.actions.worker_in_flight = false;
        apply_changeset(&mut state, ChangeSetId(41));
        assert_eq!(proposal_state(&state, 0), ChangeSetState::Applied);
        state.actions.worker_in_flight = true;
        undo_last_change(&mut state);
        assert_eq!(
            proposal_state(&state, 0),
            ChangeSetState::Applied,
            "the undo was refused"
        );
        assert_eq!(state.applied_history.len(), 1);
        assert!(favourite_in_db(&state, 1), "still applied");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The Assistant's live proposals (ratings, seen) leave a warm catalog warm on the desktop:
    /// after Apply and after Undo, with the view re-queried, it is fresh, ready (image search
    /// and cover refresh stay on), not held stale, and no rebuild was requested.
    #[test]
    fn assistant_rating_and_seen_changes_keep_the_catalog_ready() {
        let (mut state, dir) = live_desktop("assistant-catalog-ready");
        let lib = state.live_library.clone().expect("live library");
        lib.install_catalog_from_db_for_test();
        state.refresh_live_query();
        assert_eq!(lib.catalog_health_for_test(), (true, false, 0));
        state.assistant_messages.push(proposal_message(ChangeSet {
            ops: vec![
                ChangeOp::SetRating {
                    item_id: ItemId(3),
                    rating: 5,
                },
                ChangeOp::SetSeen {
                    item_id: ItemId(3),
                    seen: true,
                },
            ],
            ..mock_changeset(42, ChangeSetState::Proposed)
        }));

        apply_changeset(&mut state, ChangeSetId(42));
        assert_eq!(proposal_state(&state, 0), ChangeSetState::Applied);
        assert!(lib.is_catalog_ready());
        assert_eq!(
            lib.catalog_health_for_test(),
            (true, false, 0),
            "(fresh, held stale, rebuilds) after Apply"
        );
        assert_eq!(state.store.get_by_id(ItemId(3)).unwrap().rating, 5);

        undo_last_change(&mut state);
        assert_eq!(proposal_state(&state, 0), ChangeSetState::Undone);
        assert!(lib.is_catalog_ready());
        assert_eq!(
            lib.catalog_health_for_test(),
            (true, false, 0),
            "(fresh, held stale, rebuilds) after Undo"
        );
        assert_eq!(state.store.get_by_id(ItemId(3)).unwrap().rating, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An assistant Apply that clears the desktop's own Undo history says so in its toast.
    #[test]
    fn an_apply_that_clears_the_undo_history_says_so() {
        let (mut state, dir) = live_desktop("assistant-undo-note");
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                43,
                ChangeSetState::Proposed,
            )));
        state.apply_item_rating(ItemId(5), 3);
        assert!(state.undo.can_undo());

        apply_changeset(&mut state, ChangeSetId(43));

        assert!(!state.undo.can_undo());
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Applied: Mark favourites · earlier edits can no longer be undone")
        );
        assert!(
            state.status_toast_offers_undo(),
            "the toast's Undo still works"
        );
        undo_last_change(&mut state);
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Undone: Mark favourites"),
            "nothing left to clear"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn apply_without_a_library_is_refused_and_stays_proposed() {
        let mut state = DesktopState::default();
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                32,
                ChangeSetState::Proposed,
            )));
        apply_changeset(&mut state, ChangeSetId(32));
        assert_eq!(proposal_state(&state, 0), ChangeSetState::Proposed);
        assert!(state.applied_history.is_empty());
        assert_eq!(state.status_toast.as_deref(), Some(NO_LIBRARY_TEXT));
    }

    #[test]
    fn a_failing_op_applies_nothing_and_stays_proposed() {
        let (mut state, dir) = live_desktop("assistant-failing-op");
        let mut cs = mock_changeset(33, ChangeSetState::Proposed);
        // Item 1 is favourited first, then an op on a tag that does not exist fails.
        cs.ops.push(ChangeOp::RemoveTag {
            item_id: ItemId(2),
            tag_id: TagId(999_999),
        });
        state.assistant_messages.push(proposal_message(cs));
        apply_changeset(&mut state, ChangeSetId(33));

        assert_eq!(proposal_state(&state, 0), ChangeSetState::Proposed);
        assert!(state.applied_history.is_empty());
        assert!(
            !favourite_in_db(&state, 1),
            "the whole change set rolled back"
        );
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.starts_with("Could not apply")),
            "{:?}",
            state.status_toast
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_mode_blocks_undo_and_keeps_the_change_applied() {
        let (mut state, dir) = live_desktop("assistant-read-only-undo");
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                34,
                ChangeSetState::Proposed,
            )));
        apply_changeset(&mut state, ChangeSetId(34));
        assert_eq!(state.applied_history.len(), 1);
        state.prefs.read_only_mode = true;

        undo_last_change(&mut state);

        assert_eq!(state.applied_history.len(), 1);
        assert_eq!(proposal_state(&state, 0), ChangeSetState::Applied);
        assert!(favourite_in_db(&state, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_toast_undo_reverts_the_applied_change_set_not_the_desktop_stack() {
        let (mut state, dir) = live_desktop("assistant-toast-undo");
        state.apply_item_rating(ItemId(3), 5);
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                35,
                ChangeSetState::Proposed,
            )));
        apply_changeset(&mut state, ChangeSetId(35));
        assert!(state.status_toast_offers_undo());

        state.undo_from_toast();

        assert_eq!(proposal_state(&state, 0), ChangeSetState::Undone);
        assert!(!favourite_in_db(&state, 1));
        let lib = state.live_library.clone().unwrap();
        assert_eq!(
            lib.item_edit_states(&[ItemId(3)])[&ItemId(3)].rating,
            5,
            "the earlier desktop rating is untouched"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_op_variant_is_applied_from_the_pane_and_undone() {
        let (mut state, dir) = live_desktop("assistant-every-op");
        let lib = state.live_library.clone().unwrap();
        let kept = lib.add_tag(ItemId(1), "kept", 1).unwrap();
        let fresh = lib.add_tag(ItemId(6), "fresh", 1).unwrap();
        lib.insert_suggested_tag_for_test(ItemId(4), fresh);
        lib.move_to_trash(ItemId(7), 1).unwrap();
        let provenance = Provenance {
            source: "assistant".to_string(),
            updated_at_ms: 1,
            confidence_bps: None,
        };
        let cs = ChangeSet {
            ops: vec![
                ChangeOp::AddTag {
                    item_id: ItemId(2),
                    tag_id: fresh,
                    suggested: false,
                    provenance,
                },
                ChangeOp::RemoveTag {
                    item_id: ItemId(1),
                    tag_id: kept,
                },
                ChangeOp::AcceptSuggestedTag {
                    item_id: ItemId(4),
                    tag_id: fresh,
                },
                ChangeOp::AddToFolder {
                    item_id: ItemId(1),
                    folder_id: FolderId(9),
                },
                ChangeOp::RemoveFromFolder {
                    item_id: ItemId(2),
                    folder_id: FolderId(3),
                },
                ChangeOp::SetRating {
                    item_id: ItemId(3),
                    rating: 4,
                },
                ChangeOp::SetContentRating {
                    item_id: ItemId(3),
                    rating: ContentRating::Safe,
                },
                ChangeOp::SetFavourite {
                    item_id: ItemId(4),
                    favourite: true,
                },
                ChangeOp::SetSeen {
                    item_id: ItemId(5),
                    seen: true,
                },
                ChangeOp::SetAnnotation {
                    item_id: ItemId(5),
                    annotation: Some("note".to_string()),
                },
                ChangeOp::RenameItem {
                    item_id: ItemId(6),
                    name: "renamed".to_string(),
                },
                ChangeOp::MoveToTrash { item_id: ItemId(6) },
                ChangeOp::RestoreFromTrash { item_id: ItemId(7) },
            ],
            ..mock_changeset(36, ChangeSetState::Proposed)
        };
        let before = crate::library::change_set_fingerprint(&lib);
        state.assistant_messages.push(proposal_message(cs));
        state.refresh_live_query();
        assert!(state.store.get_by_id(ItemId(6)).is_some());

        apply_changeset(&mut state, ChangeSetId(36));

        assert_eq!(proposal_state(&state, 0), ChangeSetState::Applied);
        let applied = crate::library::change_set_fingerprint(&lib);
        for item in 1..=7 {
            assert_ne!(
                before[&item], applied[&item],
                "item {item} was changed by its op"
            );
        }
        // The views were refreshed: the trashed item left the list, the restored one came back,
        // the rating shows.
        assert!(state.store.get_by_id(ItemId(6)).is_none());
        assert!(state.store.get_by_id(ItemId(7)).is_some());
        assert_eq!(state.store.get_by_id(ItemId(3)).unwrap().rating, 4);

        undo_last_change(&mut state);

        assert_eq!(proposal_state(&state, 0), ChangeSetState::Undone);
        assert_eq!(
            crate::library::change_set_fingerprint(&lib),
            before,
            "undo restores every op's pre-image"
        );
        assert!(state.store.get_by_id(ItemId(6)).is_some());
        assert!(state.store.get_by_id(ItemId(7)).is_none());
        assert_eq!(state.store.get_by_id(ItemId(3)).unwrap().rating, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn revert_needs_a_second_click_and_undoes_later_changes() {
        let (mut state, dir) = live_desktop("assistant-revert-confirm");
        state
            .assistant_messages
            .push(user_message("Favourite them"));
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                37,
                ChangeSetState::Proposed,
            )));
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "changeset-37-apply");
        assert!(favourite_in_db(&rt.state, 1));

        click(&mut rt, "msg-0-revert");
        assert_eq!(
            rt.state.assistant_messages.len(),
            2,
            "one click changes nothing"
        );
        assert!(favourite_in_db(&rt.state, 1));
        assert_eq!(
            rt.state.assistant_confirm,
            Some((0, AssistantConfirm::Revert))
        );
        assert!(rt.find("msg-0-revert-confirm").is_some());
        assert!(rt.find("msg-0-confirm-cancel").is_some());

        expire_confirm_guard(&mut rt.state);
        click(&mut rt, "msg-0-revert-confirm");
        assert_eq!(rt.state.assistant_messages.len(), 1);
        assert!(rt.state.applied_history.is_empty());
        assert!(
            !favourite_in_db(&rt.state, 1),
            "the later change was undone"
        );
        assert_eq!(rt.state.assistant_confirm, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_revert_keeps_the_conversation_and_the_change() {
        let (mut state, dir) = live_desktop("assistant-revert-refused");
        state
            .assistant_messages
            .push(user_message("Favourite them"));
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                38,
                ChangeSetState::Proposed,
            )));
        apply_changeset(&mut state, ChangeSetId(38));
        state.prefs.read_only_mode = true;

        arm_or_disarm(&mut state, 0, AssistantConfirm::Revert);
        expire_confirm_guard(&mut state);
        confirm_armed(&mut state, 0, AssistantConfirm::Revert);

        assert_eq!(state.assistant_messages.len(), 2, "no message removed");
        assert_eq!(state.applied_history.len(), 1);
        assert_eq!(proposal_state(&state, 1), ChangeSetState::Applied);
        assert!(favourite_in_db(&state, 1));
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.starts_with("Read-only mode is on")),
            "{:?}",
            state.status_toast
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_needs_a_second_click_and_cancel_disarms_it() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(user_message("first"));
        state.assistant_messages.push(user_message("second"));
        let mut rt = runtime(state);
        rt.frame(0.0);

        click(&mut rt, "msg-1-del");
        assert_eq!(
            rt.state.assistant_messages.len(),
            2,
            "one click changes nothing"
        );
        expire_confirm_guard(&mut rt.state);
        click(&mut rt, "msg-1-confirm-cancel");
        assert_eq!(rt.state.assistant_confirm, None);
        assert!(rt.find("msg-1-del").is_some());

        click(&mut rt, "msg-1-del");
        expire_confirm_guard(&mut rt.state);
        click(&mut rt, "msg-1-del-confirm");
        assert_eq!(rt.state.assistant_messages.len(), 1);
        assert_eq!(rt.state.assistant_messages[0].content, "first");
    }

    /// Backdates the armed confirmation past [`CONFIRM_GUARD`], as if the user paused before
    /// clicking Confirm.
    fn expire_confirm_guard(s: &mut DesktopState) {
        s.assistant_confirm_armed_at = std::time::Instant::now().checked_sub(CONFIRM_GUARD * 2);
    }

    /// Double-clicks at `(x, y)`: two press/release pairs one frame apart.
    fn double_click(rt: &mut Runtime<DesktopState>, x: f32, y: f32) {
        for _ in 0..2 {
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        }
    }

    /// Whether the drawn rects `a` and `b` (`[x, y, w, h]`) overlap.
    fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }

    /// A double click anywhere on `chip` of a fresh runtime over `state` only arms the
    /// confirmation: it never runs it. Checked at the chip's left edge, centre and right edge;
    /// the Confirm chip is drawn clear of where the chip was and of the clicked point (the
    /// layout alone keeps the second click off Confirm, the guard aside).
    fn assert_double_click_only_arms(
        state: impl Fn() -> DesktopState,
        chip: &str,
        armed: (usize, AssistantConfirm),
        confirm: &str,
    ) {
        for fraction in [0.1_f32, 0.5, 0.9] {
            let mut rt = runtime(state());
            rt.frame(0.0);
            settle(&mut rt);
            let before = rt.state.assistant_messages.len();
            let chip_rect = rect(&rt, chip);
            let x = chip_rect[0] + chip_rect[2] * fraction;
            let y = chip_rect[1] + chip_rect[3] * 0.5;
            double_click(&mut rt, x, y);
            settle(&mut rt);
            assert_eq!(
                rt.state.assistant_messages.len(),
                before,
                "a double click at {fraction} of {chip} removed messages"
            );
            assert_eq!(
                rt.state.assistant_confirm,
                Some(armed),
                "{chip} at {fraction}"
            );
            let confirm_rect = rect(&rt, confirm);
            assert!(
                !overlaps(confirm_rect, chip_rect),
                "{confirm} {confirm_rect:?} is drawn over {chip} {chip_rect:?}"
            );
            assert!(
                !overlaps(confirm_rect, [x, y, 0.0, 0.0]),
                "{confirm} {confirm_rect:?} is under the click at ({x}, {y})"
            );
        }
    }

    /// A double click on Delete arms it and does not land on the Confirm chip.
    #[test]
    fn a_double_click_on_delete_deletes_nothing() {
        let state = || {
            let mut state = DesktopState::default();
            state.assistant_messages.push(user_message("first"));
            state.assistant_messages.push(user_message("second"));
            state
        };
        assert_double_click_only_arms(
            state,
            "msg-1-del",
            (1, AssistantConfirm::Delete),
            "msg-1-del-confirm",
        );
    }

    /// Revert on a (right-aligned) user message: a double click arms it and undoes nothing.
    #[test]
    fn a_double_click_on_a_user_message_revert_reverts_nothing() {
        let state = || {
            let mut state = DesktopState::default();
            state.assistant_messages.push(user_message("first"));
            state.assistant_messages.push(user_message("second"));
            state
                .assistant_messages
                .push(proposal_message(mock_changeset(
                    40,
                    ChangeSetState::Applied,
                )));
            state
        };
        assert_double_click_only_arms(
            state,
            "msg-0-revert",
            (0, AssistantConfirm::Revert),
            "msg-0-revert-confirm",
        );
    }

    /// Revert on a (left-aligned) assistant message: a double click arms it and undoes nothing.
    #[test]
    fn a_double_click_on_an_assistant_message_revert_reverts_nothing() {
        let state = || {
            let mut state = DesktopState::default();
            state.assistant_messages.push(user_message("first"));
            state.assistant_messages.push(AssistantMessage {
                role: "assistant".to_string(),
                content: "An answer".to_string(),
                proposal: None,
            });
            state.assistant_messages.push(user_message("later"));
            state
        };
        assert_double_click_only_arms(
            state,
            "msg-1-revert",
            (1, AssistantConfirm::Revert),
            "msg-1-revert-confirm",
        );
    }

    /// A transcript long enough to scroll (it sticks to the bottom), ending with `last`.
    fn long_transcript(last: AssistantMessage) -> DesktopState {
        let mut state = DesktopState::default();
        for n in 0..30 {
            state
                .assistant_messages
                .push(user_message(&format!("message {n} with some words in it")));
        }
        state.assistant_messages.push(last);
        state
    }

    /// The last user message of a scrolled transcript: opening the confirmation line pushes
    /// the chips up a line, and Confirm still stays clear of where the double click landed.
    #[test]
    fn a_double_click_on_the_last_user_revert_of_a_long_transcript_reverts_nothing() {
        assert_double_click_only_arms(
            || long_transcript(user_message("the last one")),
            "msg-30-revert",
            (30, AssistantConfirm::Revert),
            "msg-30-revert-confirm",
        );
    }

    /// The same for the last assistant message (left-aligned chips).
    #[test]
    fn a_double_click_on_the_last_assistant_revert_of_a_long_transcript_reverts_nothing() {
        assert_double_click_only_arms(
            || {
                long_transcript(AssistantMessage {
                    role: "assistant".to_string(),
                    content: "An answer".to_string(),
                    proposal: None,
                })
            },
            "msg-30-revert",
            (30, AssistantConfirm::Revert),
            "msg-30-revert-confirm",
        );
    }

    /// The same at the narrowest drawer, for both alignments.
    #[test]
    fn a_double_click_on_revert_in_the_narrowest_drawer_reverts_nothing() {
        let narrow = |last: AssistantMessage| {
            let mut state = long_transcript(last);
            state.assistant_width = crate::panel_dock::DockPanel::Assistant.min_width();
            state
        };
        assert_double_click_only_arms(
            || narrow(user_message("the last one")),
            "msg-30-revert",
            (30, AssistantConfirm::Revert),
            "msg-30-revert-confirm",
        );
        assert_double_click_only_arms(
            || {
                narrow(AssistantMessage {
                    role: "assistant".to_string(),
                    content: "An answer".to_string(),
                    proposal: None,
                })
            },
            "msg-30-revert",
            (30, AssistantConfirm::Revert),
            "msg-30-revert-confirm",
        );
    }

    /// The same for Delete on the last user message.
    #[test]
    fn a_double_click_on_the_last_delete_of_a_long_transcript_deletes_nothing() {
        assert_double_click_only_arms(
            || long_transcript(user_message("the last one")),
            "msg-30-del",
            (30, AssistantConfirm::Delete),
            "msg-30-del-confirm",
        );
    }

    /// Confirm does nothing right after arming; once the guard has passed it runs.
    #[test]
    fn confirm_waits_out_the_guard_after_arming() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(user_message("first"));
        state.assistant_messages.push(user_message("second"));
        arm_or_disarm(&mut state, 1, AssistantConfirm::Delete);
        confirm_armed(&mut state, 1, AssistantConfirm::Delete);
        assert_eq!(state.assistant_messages.len(), 2, "inside the guard");
        arm_or_disarm(&mut state, 1, AssistantConfirm::Delete);
        assert_eq!(
            state.assistant_confirm,
            Some((1, AssistantConfirm::Delete)),
            "a second click on the chip inside the guard keeps it armed"
        );
        expire_confirm_guard(&mut state);
        confirm_armed(&mut state, 1, AssistantConfirm::Delete);
        assert_eq!(state.assistant_messages.len(), 1);
        assert_eq!(state.assistant_confirm, None);
    }

    /// A click on the armed chip after the guard disarms it.
    #[test]
    fn a_later_click_on_the_armed_chip_disarms_it() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(user_message("first"));
        arm_or_disarm(&mut state, 0, AssistantConfirm::Revert);
        expire_confirm_guard(&mut state);
        arm_or_disarm(&mut state, 0, AssistantConfirm::Revert);
        assert_eq!(state.assistant_confirm, None);
        assert_eq!(state.assistant_confirm_armed_at, None);
    }

    /// Switching threads while a Revert waits for its second click disarms it: the index would
    /// name a message of the other thread.
    #[test]
    fn switching_threads_disarms_an_armed_confirmation() {
        let mut state = two_threads();
        assert_eq!(state.active_assistant_thread, 1);
        arm_or_disarm(&mut state, 0, AssistantConfirm::Revert);
        assert!(state.assistant_confirm.is_some());

        load_thread(&mut state, 0);

        assert_eq!(state.assistant_confirm, None);
        assert_eq!(state.assistant_confirm_armed_at, None);
        expire_confirm_guard(&mut state);
        confirm_armed(&mut state, 0, AssistantConfirm::Revert);
        assert_eq!(
            state.assistant_messages[0].content, "first thread",
            "nothing ran on the other thread"
        );
        assert_eq!(state.assistant_messages.len(), 1);
    }

    #[test]
    fn an_armed_confirmation_fits_inside_the_drawer() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(user_message("first"));
        state
            .assistant_messages
            .push(proposal_message(mock_changeset(
                39,
                ChangeSetState::Proposed,
            )));
        state.assistant_confirm = Some((1, AssistantConfirm::Revert));
        let mut rt = runtime(state);
        rt.frame(0.0);
        settle(&mut rt);
        assert!(rt.presented("msg-1-revert-confirm").is_some());
        assert_every_child_inside_drawer(&rt);
    }

    fn two_threads() -> DesktopState {
        let mut state = DesktopState::default();
        state.assistant_messages.push(user_message("first thread"));
        sync_active_thread(&mut state);
        create_new_thread(&mut state);
        state.assistant_messages.push(user_message("second thread"));
        sync_active_thread(&mut state);
        state
    }

    /// Restoring a cleared only thread after a new one was started gives it its own id.
    #[test]
    fn a_restored_cleared_thread_gets_its_own_id() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(user_message("keep me"));
        sync_active_thread(&mut state);
        delete_thread(&mut state, 0);
        create_new_thread(&mut state);
        restore_deleted_thread(&mut state);
        let ids: Vec<&str> = state
            .assistant_threads
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        let unique: HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(state.assistant_threads.len(), 3, "{ids:?}");
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        assert_eq!(state.assistant_messages[0].content, "keep me");
    }

    /// Thread ids stay unique when a deleted thread is restored after another was created.
    #[test]
    fn thread_ids_stay_unique_across_delete_create_and_restore() {
        let mut state = two_threads();
        create_new_thread(&mut state);
        delete_thread(&mut state, 1);
        create_new_thread(&mut state);
        restore_deleted_thread(&mut state);
        fork_thread_at(&mut state, 0);
        let ids: Vec<&str> = state
            .assistant_threads
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        let unique: HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
    }

    #[test]
    fn a_deleted_thread_comes_back_from_the_toast_undo() {
        let mut state = two_threads();
        assert_eq!(state.assistant_threads.len(), 2);
        assert_eq!(state.active_assistant_thread, 1);

        delete_thread(&mut state, 0);
        assert_eq!(state.assistant_threads.len(), 1);
        assert!(state.status_toast_offers_undo());

        state.undo_from_toast();

        assert_eq!(state.assistant_threads.len(), 2);
        assert_eq!(state.active_assistant_thread, 0);
        assert_eq!(state.assistant_messages[0].content, "first thread");
        assert_eq!(
            state.assistant_threads[1].messages[0].content,
            "second thread"
        );
        assert!(state.assistant_deleted_thread.is_none());
        assert!(!state.status_toast_offers_undo());
    }

    #[test]
    fn a_cleared_only_thread_comes_back_from_the_toast_undo() {
        let mut state = DesktopState::default();
        state.assistant_messages.push(user_message("keep me"));
        sync_active_thread(&mut state);

        delete_thread(&mut state, 0);
        assert!(state.assistant_messages.is_empty());
        assert_eq!(state.status_toast.as_deref(), Some("Cleared conversation"));
        assert!(state.status_toast_offers_undo());

        state.undo_from_toast();

        assert_eq!(state.assistant_threads.len(), 1);
        assert_eq!(state.assistant_messages.len(), 1);
        assert_eq!(state.assistant_messages[0].content, "keep me");
    }

    #[test]
    fn deleting_a_thread_from_the_list_offers_undo() {
        let mut state = two_threads();
        state.assistant_threads_open = true;
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "assistant-thread-del-1");
        assert_eq!(rt.state.assistant_threads.len(), 1);
        assert!(rt.state.status_toast_offers_undo());
        rt.state.undo_from_toast();
        assert_eq!(rt.state.assistant_threads.len(), 2);
    }
}
