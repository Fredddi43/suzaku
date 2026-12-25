//! Multi-selection Inspector batch editors for folder memberships, annotation notes, and source
//! URLs (`multi_panel` in `inspector.rs`).
//!
//! Computes common vs. mixed values across the selected items off the UI thread on
//! `DesktopState::multi_meta_worker` (cached per `DesktopState` instance by selection + library +
//! locked-folder fingerprint and generation counter, or run inline without a waker) and applies
//! edits across the whole selection in a single Undo step (`Edit::Annotations`, `Edit::Urls`,
//! `Edit::RemoveFromFolder`, and `DesktopState::assign_items_to_folder`).

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use phoenix_core::{FolderId, ItemId};
use rune::{Align, El, TextEdit, Tx, col, el, icon, row, text, text_input};

use super::{
    MULTI_TAG_SCAN_LIMIT, TYPE_CONTROL, TYPE_MICRO, TYPE_MICRO_CONTROL, format_count,
    invalidate_multi_tags, selected_ids, selection_fingerprint,
};
use crate::assets;
use crate::library::LiveLibrary;
use crate::state::{AuxDelivery, DesktopState};
use crate::theme::PhoenixTheme;

/// Summary state of a free-text item column across a multi-item selection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BatchTextValue {
    /// Every selected item has an empty value.
    #[default]
    AllEmpty,
    /// Every selected item shares this exact non-empty value.
    Uniform(String),
    /// Selected items carry differing values (or a mix of empty and non-empty).
    Mixed { with_value: usize },
}

impl BatchTextValue {
    pub fn any_present(&self) -> bool {
        !matches!(self, Self::AllEmpty)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiMetaSnapshot {
    pub folders: Vec<(FolderId, u32)>,
    pub note: BatchTextValue,
    pub url: BatchTextValue,
    /// True while `multi_meta_worker` is still computing metadata for the current selection.
    pub loading: bool,
}

fn summarize_text<'a>(
    total: usize,
    values: impl Iterator<Item = Option<&'a str>>,
) -> BatchTextValue {
    let mut non_empty = 0usize;
    let mut first: Option<&'a str> = None;
    let mut all_same = true;
    for raw in values {
        let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
        if let Some(val) = trimmed {
            non_empty += 1;
            match first {
                None => first = Some(val),
                Some(prev) if prev != val => all_same = false,
                Some(_) => {}
            }
        }
    }
    if non_empty == 0 {
        BatchTextValue::AllEmpty
    } else if non_empty == total && all_same {
        BatchTextValue::Uniform(first.unwrap_or_default().to_string())
    } else {
        BatchTextValue::Mixed {
            with_value: non_empty,
        }
    }
}

fn compute_multi_meta(
    lib: &LiveLibrary,
    ids: &[ItemId],
    locked_set: &HashSet<FolderId>,
) -> MultiMetaSnapshot {
    let memberships = lib.folder_memberships(ids);
    let mut counts: HashMap<FolderId, u32> = HashMap::new();
    for (_, fid) in memberships {
        if !locked_set.contains(&fid) {
            *counts.entry(fid).or_insert(0) += 1;
        }
    }
    let mut folders: Vec<(FolderId, u32)> = counts.into_iter().collect();
    folders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.0.cmp(&b.0.0)));
    let texts = lib.item_notes_and_urls(ids);
    let note = summarize_text(
        ids.len(),
        ids.iter()
            .map(|id| texts.get(id).and_then(|(n, _)| n.as_deref())),
    );
    let url = summarize_text(
        ids.len(),
        ids.iter()
            .map(|id| texts.get(id).and_then(|(_, u)| u.as_deref())),
    );
    MultiMetaSnapshot {
        folders,
        note,
        url,
        loading: false,
    }
}

fn multi_meta_key(lib: &Arc<LiveLibrary>, ids: &[ItemId], locked_ids: &[FolderId]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    selection_fingerprint(ids).hash(&mut h);
    lib.db_path.hash(&mut h);
    (Arc::as_ptr(lib) as usize).hash(&mut h);
    locked_ids.len().hash(&mut h);
    for fid in locked_ids {
        fid.0.hash(&mut h);
    }
    h.finish()
}

pub(crate) fn multi_selection_meta(state: &DesktopState) -> MultiMetaSnapshot {
    if state.multi_selection.is_empty() || state.multi_selection.len() > MULTI_TAG_SCAN_LIMIT {
        return MultiMetaSnapshot::default();
    }
    let ids = selected_ids(state);

    let Some(lib) = state.live_library.as_ref() else {
        return if let Some(d) = state
            .selected_item_detail
            .as_ref()
            .filter(|d| state.multi_selection.contains(&d.id))
        {
            let folders = d
                .folders
                .iter()
                .copied()
                .filter(|fid| !state.is_folder_locked(*fid))
                .map(|fid| (fid, 1))
                .collect();
            let note = summarize_text(ids.len(), std::iter::once(d.annotation.as_deref()));
            let url = summarize_text(ids.len(), std::iter::once(d.url.as_deref()));
            MultiMetaSnapshot {
                folders,
                note,
                url,
                loading: false,
            }
        } else {
            MultiMetaSnapshot::default()
        };
    };

    let mut locked_ids: Vec<FolderId> = state
        .folders
        .iter()
        .map(|f| f.id)
        .filter(|fid| state.is_folder_locked(*fid))
        .collect();
    locked_ids.sort_by_key(|fid| fid.0);

    let key = multi_meta_key(lib, &ids, &locked_ids);
    let generation = state.multi_meta_generation.load(Ordering::SeqCst);
    if let Some((cached_key, cached_gen, snap)) = state.multi_meta_cache.borrow().as_ref()
        && *cached_key == key
        && *cached_gen == generation
    {
        return snap.clone();
    }

    let locked_set: HashSet<FolderId> = locked_ids.into_iter().collect();
    let Some(waker) = state.waker.clone() else {
        let snap = compute_multi_meta(lib, &ids, &locked_set);
        state.multi_meta_pending.set(None);
        *state.multi_meta_cache.borrow_mut() = Some((key, generation, snap.clone()));
        return snap;
    };

    if state.multi_meta_pending.get() != Some((key, generation)) {
        state.multi_meta_pending.set(Some((key, generation)));
        let lib = Arc::clone(lib);
        let current_gen = Arc::clone(&state.multi_meta_generation);
        let inbox = Arc::clone(&state.aux_inbox);
        state.multi_meta_worker.submit(move || {
            if current_gen.load(Ordering::SeqCst) != generation {
                return;
            }
            let snapshot = compute_multi_meta(&lib, &ids, &locked_set);
            if current_gen.load(Ordering::SeqCst) != generation {
                return;
            }
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::MultiMeta {
                    key,
                    generation,
                    snapshot,
                });
            waker();
        });
    }

    MultiMetaSnapshot {
        loading: true,
        ..MultiMetaSnapshot::default()
    }
}

/// Identifies which free-text metadata column a multi-selection batch editor operates on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchTextField {
    Note,
    Url,
}

struct BatchTextUiSpec {
    row_key: &'static str,
    input_key: &'static str,
    save_key: &'static str,
    clear_key: &'static str,
    label: &'static str,
    max_len: usize,
    loading_placeholder: &'static str,
    empty_placeholder: &'static str,
    mixed_noun: &'static str,
}

impl BatchTextField {
    const fn blocked_action(self) -> &'static str {
        match self {
            Self::Note => "edit notes",
            Self::Url => "edit the source URL",
        }
    }

    const fn undo_subject(self) -> &'static str {
        match self {
            Self::Note => "notes",
            Self::Url => "source URL",
        }
    }

    fn extract_from_pair(self, pair: &(Option<String>, Option<String>)) -> Option<String> {
        match self {
            Self::Note => pair.0.clone(),
            Self::Url => pair.1.clone(),
        }
    }

    fn extract_from_detail(self, detail: &phoenix_core::Item) -> Option<String> {
        match self {
            Self::Note => detail.annotation.clone(),
            Self::Url => detail.url.clone(),
        }
    }

    fn make_edit(self, pairs: Vec<(ItemId, Option<String>)>) -> crate::undo::Edit {
        match self {
            Self::Note => crate::undo::Edit::Annotations(pairs),
            Self::Url => crate::undo::Edit::Urls(pairs),
        }
    }

    fn snapshot_value(self, meta: &MultiMetaSnapshot) -> &BatchTextValue {
        match self {
            Self::Note => &meta.note,
            Self::Url => &meta.url,
        }
    }

    fn draft_input(self, state: &DesktopState) -> &str {
        match self {
            Self::Note => state.batch_note_input.as_str(),
            Self::Url => state.batch_url_input.as_str(),
        }
    }

    fn draft_edit(self, state: &DesktopState) -> &TextEdit {
        match self {
            Self::Note => &state.batch_note_edit,
            Self::Url => &state.batch_url_edit,
        }
    }

    fn draft_edit_mut(self, state: &mut DesktopState) -> &mut TextEdit {
        match self {
            Self::Note => &mut state.batch_note_edit,
            Self::Url => &mut state.batch_url_edit,
        }
    }

    fn sync_draft_input_from_edit(self, state: &mut DesktopState) {
        match self {
            Self::Note => state
                .batch_note_input
                .clone_from(&state.batch_note_edit.text),
            Self::Url => state.batch_url_input.clone_from(&state.batch_url_edit.text),
        }
    }

    fn clear_draft(self, state: &mut DesktopState) {
        match self {
            Self::Note => {
                state.batch_note_input.clear();
                state.batch_note_edit = TextEdit::default();
            }
            Self::Url => {
                state.batch_url_input.clear();
                state.batch_url_edit = TextEdit::default();
            }
        }
    }

    const fn ui_spec(self) -> BatchTextUiSpec {
        match self {
            Self::Note => BatchTextUiSpec {
                row_key: "multi-notes-row",
                input_key: "multi-note-input",
                save_key: "multi-note-save",
                clear_key: "multi-note-clear",
                label: "Batch note",
                max_len: 600,
                loading_placeholder: "Loading notes…",
                empty_placeholder: "Add a note to selected items…",
                mixed_noun: "notes",
            },
            Self::Url => BatchTextUiSpec {
                row_key: "multi-source-row",
                input_key: "multi-url-input",
                save_key: "multi-url-save",
                clear_key: "multi-url-clear",
                label: "Batch source URL",
                max_len: 400,
                loading_placeholder: "Loading source URL…",
                empty_placeholder: "Add source URL to selected…",
                mixed_noun: "URLs",
            },
        }
    }
}

impl DesktopState {
    fn apply_items_text_field(
        &mut self,
        field: BatchTextField,
        ids: &[ItemId],
        value: String,
    ) -> bool {
        if self.reject_if_item_edit_blocked(field.blocked_action()) || ids.is_empty() {
            return false;
        }
        let next = (!value.trim().is_empty()).then(|| value.trim().to_string());
        let old_pairs: Vec<(ItemId, Option<String>)> = match &self.live_library {
            Some(lib) => {
                let map = lib.item_notes_and_urls(ids);
                ids.iter()
                    .map(|id| {
                        (
                            *id,
                            map.get(id).and_then(|pair| field.extract_from_pair(pair)),
                        )
                    })
                    .collect()
            }
            None => ids
                .iter()
                .map(|id| {
                    let prev = self
                        .selected_item_detail
                        .as_ref()
                        .filter(|d| d.id == *id)
                        .and_then(|d| field.extract_from_detail(d));
                    (*id, prev)
                })
                .collect(),
        };
        if old_pairs.iter().all(|(_, old)| *old == next) {
            return false;
        }
        let new_pairs: Vec<(ItemId, Option<String>)> =
            ids.iter().map(|id| (*id, next.clone())).collect();
        let redo = field.make_edit(new_pairs);
        if !self.exec_edit(&redo) {
            return false;
        }
        let subject = field.undo_subject();
        self.record_undo(
            format!("Edit {subject} on {} items", ids.len()),
            field.make_edit(old_pairs),
            redo,
        );
        field.clear_draft(self);
        self.invalidate_multi_meta();
        invalidate_multi_tags();
        self.status_toast = Some(if next.is_some() {
            format!("Updated {subject} on {} items", ids.len())
        } else {
            format!("Cleared {subject} on {} items", ids.len())
        });
        true
    }

    fn apply_batch_text_draft(&mut self, field: BatchTextField) -> bool {
        self.sync_batch_edits_selection();
        let val = field.draft_input(self).to_string();
        if val.trim().is_empty() {
            return false;
        }
        let ids = selected_ids(self);
        self.apply_items_text_field(field, &ids, val)
    }

    /// Sets the annotation note across `ids` in one Undo step (`None` / blank clears).
    pub fn apply_items_annotation(&mut self, ids: &[ItemId], note: String) -> bool {
        self.apply_items_text_field(BatchTextField::Note, ids, note)
    }

    /// Sets the source URL across `ids` in one Undo step (`None` / blank clears).
    pub fn apply_items_url(&mut self, ids: &[ItemId], url: String) -> bool {
        self.apply_items_text_field(BatchTextField::Url, ids, url)
    }

    /// Removes `folder` membership from all items in `ids` that belong to it (one Undo step).
    pub fn apply_items_remove_from_folder(&mut self, ids: &[ItemId], folder: FolderId) -> bool {
        if self.reject_if_item_edit_blocked("remove items from a folder") || ids.is_empty() {
            return false;
        }
        let had: Vec<ItemId> = match &self.live_library {
            Some(lib) => {
                let holders = lib.items_in_folder(ids, folder);
                ids.iter()
                    .copied()
                    .filter(|id| holders.contains(id))
                    .collect()
            }
            None => ids.to_vec(),
        };
        if had.is_empty() {
            return false;
        }
        let redo = crate::undo::Edit::RemoveFromFolder {
            ids: had.clone(),
            folder,
        };
        if !self.exec_edit(&redo) {
            return false;
        }
        let name = self
            .folder(folder)
            .map(|f| f.name.clone())
            .unwrap_or_else(|| format!("Folder {}", folder.0));
        self.record_undo(
            format!("Remove {} items from “{name}”", had.len()),
            crate::undo::Edit::AddToFolder {
                ids: had.clone(),
                folder,
            },
            redo,
        );
        if let Some(d) = self
            .selected_item_detail
            .as_mut()
            .filter(|d| ids.contains(&d.id))
        {
            d.folders.retain(|fid| *fid != folder);
        }
        self.invalidate_multi_meta();
        invalidate_multi_tags();
        self.status_toast = Some(format!("Removed {} items from “{name}”", had.len()));
        true
    }

    /// Resolves `raw_name` to an unlocked folder (exact case-insensitive match first, then unique
    /// prefix/substring match) and assigns `ids` to it in one Undo step.
    pub fn apply_items_add_to_named_folder(&mut self, ids: &[ItemId], raw_name: &str) -> bool {
        let query = raw_name.trim();
        if query.is_empty() || ids.is_empty() {
            return false;
        }
        let q_lower = query.to_lowercase();
        let target = self
            .folders
            .iter()
            .find(|f| !self.is_folder_locked(f.id) && f.name.to_lowercase() == q_lower)
            .or_else(|| {
                self.folders.iter().find(|f| {
                    !self.is_folder_locked(f.id) && f.name.to_lowercase().starts_with(&q_lower)
                })
            })
            .or_else(|| {
                self.folders.iter().find(|f| {
                    !self.is_folder_locked(f.id) && f.name.to_lowercase().contains(&q_lower)
                })
            })
            .map(|f| f.id);
        let Some(fid) = target else {
            self.status_toast = Some(format!("No folder matching “{query}”"));
            return false;
        };
        let ok = self.assign_items_to_folder(ids, fid, None);
        if ok {
            if let Some(d) = self
                .selected_item_detail
                .as_mut()
                .filter(|d| ids.contains(&d.id))
                && !d.folders.contains(&fid)
            {
                d.folders.push(fid);
            }
            self.batch_folder_input.clear();
            self.batch_folder_edit = TextEdit::default();
            self.invalidate_multi_meta();
            invalidate_multi_tags();
        }
        ok
    }

    /// Applies the current batch note draft if non-empty (empty input never wipes notes).
    #[cfg(test)]
    pub(crate) fn apply_batch_note_draft(&mut self) -> bool {
        self.apply_batch_text_draft(BatchTextField::Note)
    }

    /// Applies the current batch source URL draft if non-empty (empty input never wipes URLs).
    #[cfg(test)]
    pub(crate) fn apply_batch_url_draft(&mut self) -> bool {
        self.apply_batch_text_draft(BatchTextField::Url)
    }

    /// Applies the current batch folder draft if non-empty.
    pub(crate) fn apply_batch_folder_draft(&mut self) -> bool {
        self.sync_batch_edits_selection();
        let raw = self.batch_folder_input.clone();
        if raw.trim().is_empty() {
            return false;
        }
        let ids = selected_ids(self);
        self.apply_items_add_to_named_folder(&ids, &raw)
    }
}

fn drafts_match_selection(state: &DesktopState) -> bool {
    state.batch_edits_selection.is_none()
        || state.batch_edits_selection == state.multi_selection_fingerprint()
}

fn mini_action_btn(
    key: impl Into<String>,
    label: &'static str,
    enabled: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let mut btn = el()
        .key(key.into())
        .h(26.0)
        .px(8.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(label)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .child(text(label).font(TYPE_MICRO_CONTROL).color(if enabled {
            theme.text_primary
        } else {
            theme.text_tertiary
        }));
    if enabled {
        btn = btn
            .focusable(true)
            .hover_fill(theme.ctl_strong)
            .on_press(on_press);
    } else {
        btn = btn.opacity(0.45);
    }
    btn
}

pub(crate) fn multi_folders_section(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let total = state.multi_selection.len() as u32;
    let meta = multi_selection_meta(state);
    let mut section = col().key("multi-folders").w_full().gap(5.0);

    if state.multi_selection.len() > MULTI_TAG_SCAN_LIMIT {
        section = section.child(
            text(format!(
                "Folders are listed for up to {} selected items",
                format_count(MULTI_TAG_SCAN_LIMIT as u32)
            ))
            .key("multi-folders-too-many")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary),
        );
    } else if meta.loading {
        section = section.child(
            text("Loading folders…")
                .key("multi-folders-loading")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    } else if meta.folders.is_empty() {
        section = section.child(
            text("Unfiled across the selection")
                .key("multi-folders-empty")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    } else {
        let mut pills = row()
            .key("multi-folder-pills")
            .w_full()
            .flex_wrap()
            .gap(5.0);
        for (fid, count) in meta.folders.iter().copied().take(24) {
            let name = state
                .folder(fid)
                .map(|f| f.name.clone())
                .unwrap_or_else(|| format!("Folder {}", fid.0));
            let label = if count >= total {
                name.clone()
            } else {
                format!("{name} · {count}")
            };
            pills = pills.child(
                row()
                    .key(format!("multi-folder-pill-{}", fid.0))
                    .h(22.0)
                    .pl(7.0)
                    .pr(4.0)
                    .gap(4.0)
                    .radius(11.0)
                    .center_y()
                    .fill(theme.ctl)
                    .border(1.0, theme.border)
                    .child(icon(&assets::FOLDER_SIMPLE, 11.0).color(theme.text_tertiary))
                    .child(
                        el().key(format!("multi-folder-open-{}", fid.0))
                            .role("button")
                            .label(format!("Open folder {name}"))
                            .focusable(true)
                            .on_press(move |s: &mut DesktopState| s.open_folder_generic(fid))
                            .child(
                                text(label)
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(theme.text_secondary)
                                    .truncate(),
                            ),
                    )
                    .child(
                        el().key(format!("multi-folder-remove-{}", fid.0))
                            .size(16.0, 16.0)
                            .radius(8.0)
                            .center()
                            .role("button")
                            .label(format!("Remove selection from {name}"))
                            .focusable(true)
                            .hover_fill(theme.hover)
                            .on_press(move |s: &mut DesktopState| {
                                let ids = selected_ids(s);
                                s.apply_items_remove_from_folder(&ids, fid);
                            })
                            .child(
                                text("×")
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(theme.text_tertiary),
                            ),
                    ),
            );
        }
        section = section.child(pills);
    }

    let drafts_valid = drafts_match_selection(state);
    let empty_edit = TextEdit::default();
    let folder_edit = if drafts_valid {
        &state.batch_folder_edit
    } else {
        &empty_edit
    };
    let folder_text = if drafts_valid {
        state.batch_folder_input.as_str()
    } else {
        ""
    };
    let can_add_folder = !folder_text.trim().is_empty();

    let assign_row = row()
        .key("multi-folder-add-row")
        .w_full()
        .h(26.0)
        .gap(4.0)
        .center_y()
        .child(
            text_input(folder_edit, TYPE_CONTROL)
                .key("multi-folder-input")
                .single_line()
                .max_len(120)
                .h(26.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.ctl)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("Add selection to folder")
                .placeholder("Add to folder…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| {
                    s.sync_batch_edits_selection();
                    &mut s.batch_folder_edit
                })
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.batch_edits_selection = s.multi_selection_fingerprint();
                    s.batch_folder_input.clone_from(&s.batch_folder_edit.text);
                })
                .on_submit(|s: &mut DesktopState, _tx| {
                    s.apply_batch_folder_draft();
                }),
        )
        .child(mini_action_btn(
            "multi-folder-add-btn",
            "Add",
            can_add_folder,
            theme,
            |s: &mut DesktopState| {
                s.apply_batch_folder_draft();
            },
        ));
    section = section.child(assign_row);

    let q = folder_text.trim().to_lowercase();
    if !q.is_empty() {
        let mut picks = row()
            .key("multi-folder-suggestions")
            .w_full()
            .flex_wrap()
            .gap(4.0);
        let mut any = false;
        for folder in state
            .folders
            .iter()
            .filter(|f| !state.is_folder_locked(f.id) && f.name.to_lowercase().contains(&q))
            .take(6)
        {
            any = true;
            let fid = folder.id;
            let fname = folder.name.clone();
            picks = picks.child(
                el().key(format!("multi-folder-pick-{}", fid.0))
                    .h(20.0)
                    .px(6.0)
                    .radius(4.0)
                    .center()
                    .role("button")
                    .label(format!("Assign to {fname}"))
                    .focusable(true)
                    .fill(theme.ctl)
                    .hover_fill(theme.ctl_strong)
                    .border(1.0, theme.border)
                    .on_press(move |s: &mut DesktopState| {
                        let ids = selected_ids(s);
                        if s.assign_items_to_folder(&ids, fid, None) {
                            s.batch_folder_input.clear();
                            s.batch_folder_edit = TextEdit::default();
                            s.invalidate_multi_meta();
                            invalidate_multi_tags();
                        }
                    })
                    .child(
                        text(fname)
                            .font(TYPE_MICRO_CONTROL)
                            .color(theme.text_secondary)
                            .truncate(),
                    ),
            );
        }
        if any {
            section = section.child(picks);
        }
    }
    section
}

fn multi_text_field_section(
    state: &DesktopState,
    theme: &PhoenixTheme,
    field: BatchTextField,
    extra_for_value: impl FnOnce(&BatchTextValue) -> Option<El>,
) -> El {
    let spec = field.ui_spec();
    let meta = multi_selection_meta(state);
    let value = field.snapshot_value(&meta);
    let placeholder = if meta.loading {
        spec.loading_placeholder.to_string()
    } else {
        match value {
            BatchTextValue::AllEmpty => spec.empty_placeholder.to_string(),
            BatchTextValue::Uniform(val) => val.clone(),
            BatchTextValue::Mixed { with_value } => format!(
                "Multiple {} ({with_value} set) — enter to replace all…",
                spec.mixed_noun
            ),
        }
    };
    let has_any = !meta.loading && value.any_present();
    let drafts_valid = drafts_match_selection(state);
    let empty_edit = TextEdit::default();
    let edit = if drafts_valid {
        field.draft_edit(state)
    } else {
        &empty_edit
    };
    let draft_text = if drafts_valid {
        field.draft_input(state)
    } else {
        ""
    };
    let can_apply = !draft_text.trim().is_empty();

    let mut row_el = row()
        .key(spec.row_key)
        .w_full()
        .h(26.0)
        .gap(4.0)
        .center_y()
        .child(
            text_input(edit, TYPE_CONTROL)
                .key(spec.input_key)
                .single_line()
                .max_len(spec.max_len)
                .h(26.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.ctl)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label(spec.label)
                .placeholder(placeholder, theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(move |s: &mut DesktopState| {
                    s.sync_batch_edits_selection();
                    field.draft_edit_mut(s)
                })
                .on_input_change(move |s: &mut DesktopState, _tx| {
                    s.batch_edits_selection = s.multi_selection_fingerprint();
                    field.sync_draft_input_from_edit(s);
                })
                .on_submit(move |s: &mut DesktopState, _tx| {
                    s.apply_batch_text_draft(field);
                }),
        )
        .child(mini_action_btn(
            spec.save_key,
            "Apply",
            can_apply,
            theme,
            move |s: &mut DesktopState| {
                s.apply_batch_text_draft(field);
            },
        ));
    if !meta.loading
        && let Some(extra) = extra_for_value(value)
    {
        row_el = row_el.child(extra);
    }
    if has_any {
        row_el = row_el.child(mini_action_btn(
            spec.clear_key,
            "Clear",
            true,
            theme,
            move |s: &mut DesktopState| {
                let ids = selected_ids(s);
                s.apply_items_text_field(field, &ids, String::new());
            },
        ));
    }
    row_el
}

pub(crate) fn multi_notes_section(state: &DesktopState, theme: &PhoenixTheme) -> El {
    multi_text_field_section(state, theme, BatchTextField::Note, |_| None)
}

pub(crate) fn multi_url_section(state: &DesktopState, theme: &PhoenixTheme) -> El {
    multi_text_field_section(state, theme, BatchTextField::Url, |value| {
        let BatchTextValue::Uniform(target) = value else {
            return None;
        };
        let target = target.clone();
        Some(
            el().key("multi-url-open")
                .size(24.0, 24.0)
                .radius(4.0)
                .center()
                .role("button")
                .label("Open shared source URL in the browser")
                .focusable(true)
                .hover_fill(theme.hover)
                .on_press_tx(
                    move |s: &mut DesktopState, tx: &mut Tx| match tx.open_url(&target) {
                        Ok(()) => s.status_toast = Some(format!("Opening {target}")),
                        Err(_) => {
                            s.status_toast = Some("That source URL cannot be opened".to_string());
                        }
                    },
                )
                .child(icon(&assets::EXTERNAL_LINK, 15.0).color(theme.text_secondary)),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_text_distinguishes_empty_uniform_and_mixed_batches() {
        assert_eq!(
            summarize_text(3, [None, Some(""), Some("   ")].into_iter()),
            BatchTextValue::AllEmpty
        );
        assert_eq!(
            summarize_text(
                2,
                [Some(" https://eagle.cool "), Some("https://eagle.cool")].into_iter()
            ),
            BatchTextValue::Uniform("https://eagle.cool".into())
        );
        assert_eq!(
            summarize_text(3, [Some("alpha"), None, Some("alpha")].into_iter()),
            BatchTextValue::Mixed { with_value: 2 }
        );
        assert_eq!(
            summarize_text(2, [Some("alpha"), Some("beta")].into_iter()),
            BatchTextValue::Mixed { with_value: 2 }
        );
    }

    #[test]
    fn batch_notes_urls_and_folders_apply_and_undo_in_one_step() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lib = std::sync::Arc::new(
            crate::library::LiveLibrary::open(&dir.path().join("batch.db")).expect("db"),
        );
        let f_ref = lib.create_folder("References", None).expect("folder");
        {
            use phoenix_db::items::ItemRepository as _;
            let mut db = phoenix_db::PhoenixDb::open(dir.path().join("batch.db")).expect("open");
            let mut items = Vec::new();
            for (id, eid, note) in [(1u32, "E1", Some("first")), (2u32, "E2", None)] {
                items.push(phoenix_core::Item {
                    id: ItemId(id),
                    eagle_id: phoenix_core::EagleId(eid.into()),
                    name: format!("img-{id}"),
                    ext: "png".into(),
                    kind: phoenix_core::MediaKind::Image,
                    size_bytes: 10,
                    width: 10,
                    height: 10,
                    duration_ms: None,
                    created_at_ms: 1,
                    modified_at_ms: 1,
                    rating: 0,
                    content_rating: phoenix_core::ContentRating::Unrated,
                    favourite: false,
                    seen: false,
                    trashed_at_ms: None,
                    url: None,
                    annotation: note.map(str::to_string),
                    blake3_hash: None,
                    phash: None,
                    thumbhash: None,
                    folders: Vec::new(),
                    tags: Vec::new(),
                    palettes: Vec::new(),
                    eagle_extra_json: None,
                });
            }
            db.upsert_items_batch(&items).expect("upsert");
        }

        let ids = vec![ItemId(1), ItemId(2)];
        let mut s = DesktopState {
            folders: vec![f_ref.clone()],
            live_library: Some(std::sync::Arc::clone(&lib)),
            multi_selection: ids.iter().copied().collect(),
            ..DesktopState::default()
        };
        s.touch_folder_tree();

        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Mixed { with_value: 1 }
        );

        assert!(s.apply_items_annotation(&ids, "shared brief".into()));
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Uniform("shared brief".into())
        );
        assert!(s.undo_last_edit());
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Mixed { with_value: 1 }
        );

        let sample_url = format!("{}://example.com/ref", "https");
        assert!(s.apply_items_url(&ids, sample_url.clone()));
        assert_eq!(
            multi_selection_meta(&s).url,
            BatchTextValue::Uniform(sample_url)
        );
        assert!(s.undo_last_edit());
        assert_eq!(multi_selection_meta(&s).url, BatchTextValue::AllEmpty);

        assert!(s.apply_items_add_to_named_folder(&ids, "refer"));
        assert_eq!(multi_selection_meta(&s).folders, vec![(f_ref.id, 2)]);
        assert!(s.apply_items_remove_from_folder(&ids, f_ref.id));
        assert!(multi_selection_meta(&s).folders.is_empty());
        assert!(s.undo_last_edit());
        assert_eq!(multi_selection_meta(&s).folders, vec![(f_ref.id, 2)]);
    }

    fn make_test_item(
        id: u32,
        eid: &str,
        note: Option<&str>,
        url: Option<&str>,
        folders: Vec<FolderId>,
    ) -> phoenix_core::Item {
        phoenix_core::Item {
            id: ItemId(id),
            eagle_id: phoenix_core::EagleId(eid.into()),
            name: format!("img-{id}"),
            ext: "png".into(),
            kind: phoenix_core::MediaKind::Image,
            size_bytes: 10,
            width: 10,
            height: 10,
            duration_ms: None,
            created_at_ms: 1,
            modified_at_ms: 1,
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            trashed_at_ms: None,
            url: url.map(str::to_string),
            annotation: note.map(str::to_string),
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders,
            tags: Vec::new(),
            palettes: Vec::new(),
            eagle_extra_json: None,
        }
    }

    #[test]
    fn background_coalescing_worker_delivers_snapshot_without_leaking_previous_selection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("bg_meta.db");
        let lib = Arc::new(crate::library::LiveLibrary::open(&db_path).expect("db"));
        let f_a = lib.create_folder("FolderA", None).expect("folder A");
        let f_b = lib.create_folder("FolderB", None).expect("folder B");
        let url_a = format!("{}://one.example", "https");
        let url_b = format!("{}://two.example", "https");
        {
            use phoenix_db::items::ItemRepository as _;
            let mut db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.upsert_items_batch(&[
                make_test_item(1, "E1", Some("first-group"), Some(&url_a), vec![f_a.id]),
                make_test_item(2, "E2", Some("first-group"), Some(&url_a), vec![f_a.id]),
                make_test_item(3, "E3", Some("second-group"), Some(&url_b), vec![f_b.id]),
                make_test_item(4, "E4", Some("second-group"), Some(&url_b), vec![f_b.id]),
            ])
            .expect("upsert");
        }

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut s = DesktopState {
            folders: vec![f_a.clone(), f_b.clone()],
            live_library: Some(Arc::clone(&lib)),
            multi_selection: [ItemId(1), ItemId(2)].into_iter().collect(),
            waker: Some(Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            })),
            ..DesktopState::default()
        };
        s.touch_folder_tree();

        // First call with waker returns loading state immediately without blocking or stale data.
        let loading = multi_selection_meta(&s);
        assert!(loading.loading);
        assert!(loading.folders.is_empty());
        assert_eq!(loading.note, BatchTextValue::AllEmpty);
        assert_eq!(loading.url, BatchTextValue::AllEmpty);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while wakes.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(wakes.load(Ordering::SeqCst) >= 1, "worker must wake UI");
        assert!(s.drain_aux(), "drain_aux applies delivered MultiMeta");

        let loaded = multi_selection_meta(&s);
        assert!(!loaded.loading);
        assert_eq!(loaded.folders, vec![(f_a.id, 2)]);
        assert_eq!(loaded.note, BatchTextValue::Uniform("first-group".into()));
        assert_eq!(loaded.url, BatchTextValue::Uniform(url_a));

        // Switching to a NEW selection must NEVER display the previous selection's chips/note/URL.
        let prev_wakes = wakes.load(Ordering::SeqCst);
        s.multi_selection = [ItemId(3), ItemId(4)].into_iter().collect();
        let next_loading = multi_selection_meta(&s);
        assert!(next_loading.loading);
        assert!(next_loading.folders.is_empty());
        assert_eq!(next_loading.note, BatchTextValue::AllEmpty);
        assert_eq!(next_loading.url, BatchTextValue::AllEmpty);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while wakes.load(Ordering::SeqCst) == prev_wakes && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(s.drain_aux());
        let next_loaded = multi_selection_meta(&s);
        assert!(!next_loaded.loading);
        assert_eq!(next_loaded.folders, vec![(f_b.id, 2)]);
        assert_eq!(
            next_loaded.note,
            BatchTextValue::Uniform("second-group".into())
        );
        assert_eq!(next_loaded.url, BatchTextValue::Uniform(url_b));
    }

    #[test]
    fn multi_meta_invalidates_across_library_switch_generation_bump_and_undo_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_a = dir.path().join("lib_a.db");
        let db_b = dir.path().join("lib_b.db");
        let lib_a = Arc::new(crate::library::LiveLibrary::open(&db_a).expect("db_a"));
        let lib_b = Arc::new(crate::library::LiveLibrary::open(&db_b).expect("db_b"));
        {
            use phoenix_db::items::ItemRepository as _;
            let mut a = phoenix_db::PhoenixDb::open(&db_a).expect("open a");
            a.upsert_items_batch(&[
                make_test_item(1, "EA1", Some("from-lib-a"), None, Vec::new()),
                make_test_item(2, "EA2", Some("from-lib-a"), None, Vec::new()),
            ])
            .expect("upsert a");
            let mut b = phoenix_db::PhoenixDb::open(&db_b).expect("open b");
            b.upsert_items_batch(&[
                make_test_item(1, "EB1", Some("from-lib-b"), None, Vec::new()),
                make_test_item(2, "EB2", Some("from-lib-b"), None, Vec::new()),
            ])
            .expect("upsert b");
        }

        let ids = vec![ItemId(1), ItemId(2)];
        let mut s = DesktopState {
            live_library: Some(Arc::clone(&lib_a)),
            multi_selection: ids.iter().copied().collect(),
            ..DesktopState::default()
        };
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Uniform("from-lib-a".into())
        );

        // 1. Stale generation delivery in aux_inbox is dropped after invalidate_multi_meta().
        let old_gen = s.multi_meta_generation.load(Ordering::SeqCst);
        s.multi_meta_pending.set(Some((42, old_gen)));
        s.invalidate_multi_meta();
        s.aux_inbox.lock().unwrap().push(AuxDelivery::MultiMeta {
            key: 42,
            generation: old_gen,
            snapshot: MultiMetaSnapshot {
                note: BatchTextValue::Uniform("stale".into()),
                ..Default::default()
            },
        });
        assert!(!s.drain_aux(), "stale-generation MultiMeta must be dropped");

        // 2. Full undo stack (UNDO_CAP = 100): undo_len stays capped at 100, yet generation bump
        //    still invalidates cached metadata immediately.
        for i in 0..105usize {
            assert!(s.apply_items_annotation(&ids, format!("note-{i}")));
        }
        assert_eq!(s.undo.undo_len(), 100);
        assert!(!s.undo.can_redo());
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Uniform("note-104".into())
        );
        assert!(s.apply_items_annotation(&ids, "after-cap".into()));
        assert_eq!(s.undo.undo_len(), 100);
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Uniform("after-cap".into())
        );

        // 3. Switching libraries (even with identical ItemIds) never leaks the prior library cache.
        s.live_library = Some(Arc::clone(&lib_b));
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Uniform("from-lib-b".into())
        );
    }

    #[test]
    fn empty_apply_guard_preserves_notes_and_urls_while_clear_removes_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("empty_apply.db");
        let lib = Arc::new(crate::library::LiveLibrary::open(&db_path).expect("db"));
        let sample_url = format!("{}://keep.example/item", "https");
        {
            use phoenix_db::items::ItemRepository as _;
            let mut db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.upsert_items_batch(&[
                make_test_item(1, "E1", Some("keep-me"), Some(&sample_url), Vec::new()),
                make_test_item(2, "E2", Some("keep-me"), Some(&sample_url), Vec::new()),
            ])
            .expect("upsert");
        }

        let ids = [ItemId(1), ItemId(2)];
        let mut s = DesktopState {
            live_library: Some(Arc::clone(&lib)),
            multi_selection: ids.into_iter().collect(),
            ..DesktopState::default()
        };
        s.sync_batch_edits_selection();

        // Whitespace-only / empty drafts must not wipe existing values.
        s.batch_note_input = "   ".into();
        s.batch_url_input = "".into();
        assert!(!s.apply_batch_note_draft());
        assert!(!s.apply_batch_url_draft());
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Uniform("keep-me".into())
        );
        assert_eq!(
            multi_selection_meta(&s).url,
            BatchTextValue::Uniform(sample_url.clone())
        );

        // In the rendered UI, clicking disabled Apply does nothing, while clicking Clear wipes.
        let view = |state: &DesktopState, _cx: &mut rune::Cx<DesktopState>| {
            let theme = PhoenixTheme::studio(true);
            col()
                .w(320.0)
                .gap(8.0)
                .child(multi_notes_section(state, &theme))
                .child(multi_url_section(state, &theme))
        };
        let mut rt = rune::Runtime::new(
            s,
            view,
            (400.0, 200.0),
            rune::Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);

        // Clicking Apply while empty must leave both values untouched.
        if let Some((x, y)) = rt.find("multi-note-save") {
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
        }
        if let Some((x, y)) = rt.find("multi-url-save") {
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
        }
        assert_eq!(
            multi_selection_meta(&rt.state).note,
            BatchTextValue::Uniform("keep-me".into())
        );
        assert_eq!(
            multi_selection_meta(&rt.state).url,
            BatchTextValue::Uniform(sample_url)
        );

        // Clicking Clear removes notes and URLs explicitly.
        let (nx, ny) = rt.find("multi-note-clear").expect("note Clear visible");
        rt.pointer_down(nx, ny);
        rt.pointer_up(nx, ny);
        rt.frame(0.0);
        assert_eq!(
            multi_selection_meta(&rt.state).note,
            BatchTextValue::AllEmpty
        );

        let (ux, uy) = rt.find("multi-url-clear").expect("url Clear visible");
        rt.pointer_down(ux, uy);
        rt.pointer_up(ux, uy);
        rt.frame(0.0);
        assert_eq!(
            multi_selection_meta(&rt.state).url,
            BatchTextValue::AllEmpty
        );
    }

    #[test]
    fn batch_drafts_clear_on_selection_changes_including_trash_and_folder_lock() {
        let mut s = DesktopState {
            folders: vec![phoenix_core::Folder {
                id: FolderId(9),
                eagle_id: None,
                parent_id: None,
                name: "Locked".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: Some(r#"{"password":"pw"}"#.into()),
            }],
            multi_selection: [ItemId(1), ItemId(2)].into_iter().collect(),
            selected_item: Some(ItemId(1)),
            ..DesktopState::default()
        };
        s.touch_folder_tree();
        assert!(s.try_unlock_folder(FolderId(9), "pw"));

        let seed_drafts = |st: &mut DesktopState| {
            st.sync_batch_edits_selection();
            st.batch_note_input = "draft-note".into();
            st.batch_note_edit = TextEdit::new("draft-note");
            st.batch_url_input = "https://draft.example".into();
            st.batch_url_edit = TextEdit::new("https://draft.example");
            st.batch_folder_input = "Ref".into();
            st.batch_folder_edit = TextEdit::new("Ref");
        };

        // 1. Trashing a non-primary item in the selection clears batch drafts.
        seed_drafts(&mut s);
        let trashed: HashSet<ItemId> = [ItemId(2)].into_iter().collect();
        s.finish_items_trashed(&trashed);
        assert!(!s.has_batch_edit_drafts());

        // 2. Navigating to a folder via inspector's open_folder_items clears batch drafts.
        s.multi_selection = [ItemId(1), ItemId(2)].into_iter().collect();
        seed_drafts(&mut s);
        super::super::open_folder_items(&mut s, FolderId(9));
        assert!(!s.has_batch_edit_drafts());

        // 3. Re-locking a folder clears selection and batch drafts.
        s.multi_selection = [ItemId(1), ItemId(2)].into_iter().collect();
        seed_drafts(&mut s);
        s.lock_folder_again(FolderId(9));
        assert!(!s.has_batch_edit_drafts());

        // 4. Even a raw multi_selection mutation cannot leak a stale draft into Apply.
        s.multi_selection = [ItemId(1), ItemId(2)].into_iter().collect();
        seed_drafts(&mut s);
        s.multi_selection = [ItemId(3), ItemId(4)].into_iter().collect();
        assert!(!s.apply_batch_note_draft());
        assert!(!s.has_batch_edit_drafts());
    }

    #[test]
    fn read_only_mode_blocks_batch_note_and_url_edits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("readonly_batch.db");
        let lib = Arc::new(crate::library::LiveLibrary::open(&db_path).expect("db"));
        {
            use phoenix_db::items::ItemRepository as _;
            let mut db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.upsert_items_batch(&[
                make_test_item(1, "E1", Some("orig-note"), None, Vec::new()),
                make_test_item(2, "E2", Some("orig-note"), None, Vec::new()),
            ])
            .expect("upsert");
        }

        let ids = vec![ItemId(1), ItemId(2)];
        let mut s = DesktopState {
            live_library: Some(Arc::clone(&lib)),
            multi_selection: ids.iter().copied().collect(),
            ..DesktopState::default()
        };
        s.prefs.read_only_mode = true;

        assert!(!s.apply_items_annotation(&ids, "blocked-note".into()));
        assert!(!s.apply_items_url(&ids, "https://blocked.example".into()));
        assert_eq!(
            multi_selection_meta(&s).note,
            BatchTextValue::Uniform("orig-note".into())
        );
        assert_eq!(multi_selection_meta(&s).url, BatchTextValue::AllEmpty);
    }
}
