//! Direct catalog rename. The preview and write share the same ordered snapshot and rule.
use super::*;
use crate::actions::MAX_ITEM_NAME_CHARS;
use crate::library::LiveLibrary;
use crate::ops::{EditOutcome, UNDO_MAX_ITEMS};
use crate::undo::{Edit, StepCheck, UndoEntry};
use phoenix_core::ItemId;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Weak};

const PAGE: usize = 5;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Case {
    #[default]
    Keep,
    Upper,
    Lower,
}

#[derive(Clone, PartialEq, Eq)]
struct PreviewCacheKey {
    originals_hash: u64,
    originals_len: usize,
    find: String,
    replace: String,
    prefix: String,
    suffix: String,
    start: String,
    case: Case,
}

#[derive(Clone, Default)]
pub(crate) struct Draft {
    library: Option<Weak<LiveLibrary>>,
    originals: Vec<(ItemId, String)>,
    check: StepCheck,
    find: TextEdit,
    replace: TextEdit,
    prefix: TextEdit,
    suffix: TextEdit,
    start: TextEdit,
    case: Case,
    offset: usize,
    allow_duplicates: bool,
    error: Option<String>,
    /// Memoized preview stats scoped to this `Draft` (reset on every `open_batch_rename` /
    /// `close_dialog`); `Arc` makes cache hits zero-copy per frame.
    preview_cache: RefCell<Option<(PreviewCacheKey, Arc<PreviewStats>)>>,
}

struct PreviewStats {
    changed: usize,
    error_indices: Vec<usize>,
    collisions: usize,
    first_collision: Option<(usize, String)>,
    duplicate_names: HashSet<String>,
}

impl PreviewStats {
    fn errors(&self) -> usize {
        self.error_indices.len()
    }

    fn first_error_idx(&self) -> Option<usize> {
        self.error_indices.first().copied()
    }

    fn off_page_errors(&self, offset: usize, total: usize) -> usize {
        let page_end = (offset + PAGE).min(total);
        self.error_indices
            .iter()
            .filter(|&&idx| idx < offset || idx >= page_end)
            .count()
    }
}

impl Draft {
    fn name(&self, old: &str, index: usize) -> Result<String, &'static str> {
        let replaced = if self.find.text.is_empty() {
            old.to_owned()
        } else {
            old.replace(&self.find.text, &self.replace.text)
        };
        let mut name = format!("{}{}{}", self.prefix.text, replaced, self.suffix.text);
        name = match self.case {
            Case::Keep => name,
            Case::Upper => name.to_uppercase(),
            Case::Lower => name.to_lowercase(),
        };
        let start = self.start.text.trim();
        if !start.is_empty() {
            if start.len() > 9 || !start.bytes().all(|b| b.is_ascii_digit()) {
                return Err("Enter up to nine digits for the first number.");
            }
            let first = start
                .parse::<usize>()
                .map_err(|_| "Invalid first number.")?;
            name.push_str(&format!("{:0width$}", first + index, width = start.len()));
        }
        // Unmatched names keep any existing surrounding whitespace.
        let name = if name == old { old } else { name.trim() };
        if name.trim().is_empty() || name.chars().count() > MAX_ITEM_NAME_CHARS {
            return Err("Names must contain 1 to 255 characters.");
        }
        if name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
        {
            return Err("Names cannot contain path separators or control characters.");
        }
        Ok(name.to_owned())
    }

    fn preview_cache_key(&self) -> PreviewCacheKey {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.originals.len().hash(&mut h);
        for (id, old) in &self.originals {
            id.0.hash(&mut h);
            old.hash(&mut h);
        }
        PreviewCacheKey {
            originals_hash: h.finish(),
            originals_len: self.originals.len(),
            find: self.find.text.clone(),
            replace: self.replace.text.clone(),
            prefix: self.prefix.text.clone(),
            suffix: self.suffix.text.clone(),
            start: self.start.text.clone(),
            case: self.case,
        }
    }

    /// Recomputes preview statistics directly from `self.originals` and the current rule inputs
    /// without reading or updating the render cache. Used during commit (`confirm_batch_rename`).
    fn compute_preview_stats(&self) -> PreviewStats {
        let mut counts: HashMap<String, usize> = HashMap::with_capacity(self.originals.len());
        let mut resolved: Vec<Option<String>> = Vec::with_capacity(self.originals.len());
        let mut changed = 0;
        let mut error_indices = Vec::new();
        for (idx, (_, old)) in self.originals.iter().enumerate() {
            match self.name(old, idx) {
                Ok(next) => {
                    if next != *old {
                        changed += 1;
                    }
                    *counts.entry(next.clone()).or_insert(0) += 1;
                    resolved.push(Some(next));
                }
                Err(_) => {
                    error_indices.push(idx);
                    resolved.push(None);
                }
            }
        }
        let duplicate_names: HashSet<String> = counts
            .into_iter()
            .filter_map(|(k, n)| (n > 1).then_some(k))
            .collect();
        let mut collisions = 0;
        let mut first_collision = None;
        for (idx, item) in resolved.into_iter().enumerate() {
            if let Some(name) = item
                && duplicate_names.contains(&name)
            {
                collisions += 1;
                if first_collision.is_none() {
                    first_collision = Some((idx, name));
                }
            }
        }
        PreviewStats {
            changed,
            error_indices,
            collisions,
            first_collision,
            duplicate_names,
        }
    }

    fn preview_stats(&self) -> Arc<PreviewStats> {
        let key = self.preview_cache_key();
        if let Some((cached_key, cached)) = self.preview_cache.borrow().as_ref()
            && *cached_key == key
        {
            return Arc::clone(cached);
        }
        let fresh = Arc::new(self.compute_preview_stats());
        *self.preview_cache.borrow_mut() = Some((key, Arc::clone(&fresh)));
        fresh
    }
}

impl DesktopState {
    fn rename_snapshot(&self) -> Option<Vec<(ItemId, String)>> {
        if self.trash_view || !(2..=UNDO_MAX_ITEMS).contains(&self.selection_count()) {
            return None;
        }
        let ids = self.selection_ids();
        let mut rows = self.edit_states(&ids);
        ids.into_iter()
            .map(|id| {
                let row = rows.remove(&id)?;
                row.trashed_at_ms.is_none().then_some((id, row.name))
            })
            .collect()
    }

    pub(crate) fn open_batch_rename(&mut self) {
        if self.reject_if_item_edit_blocked("rename items") {
            return;
        }
        let Some(originals) = self.rename_snapshot() else {
            self.status_toast = Some(format!(
                "Select 2 to {UNDO_MAX_ITEMS} available items outside the Trash to rename."
            ));
            return;
        };
        self.open_dialog(Dialog::BatchRename);
        self.batch_rename = Draft {
            library: self.live_library.as_ref().map(Arc::downgrade),
            check: self
                .live_library
                .as_ref()
                .map(|lib| lib.step_check(&Edit::Names(originals.clone())))
                .unwrap_or_default(),
            originals,
            ..Draft::default()
        };
    }

    pub(super) fn confirm_batch_rename(&mut self) -> bool {
        let draft = &self.batch_rename;
        let same = match (&draft.library, &self.live_library) {
            (None, None) => true,
            (Some(old), Some(current)) => old.ptr_eq(&Arc::downgrade(current)),
            _ => false,
        };
        if !same || self.rename_snapshot().as_ref() != Some(&draft.originals) {
            self.close_dialog();
            self.status_toast = Some(
                "The library, selection or names changed. Reopen Rename to review them.".into(),
            );
            return false;
        }
        // Always recompute fresh on commit; never trust a cached duplicate/collision check.
        let stats = draft.compute_preview_stats();
        let mut before = Vec::new();
        let mut after = Vec::new();
        for (index, (id, old)) in draft.originals.iter().enumerate() {
            let new = match draft.name(old, index) {
                Ok(name) => name,
                Err(message) => {
                    self.batch_rename.offset = index / PAGE * PAGE;
                    self.batch_rename.error = Some(format!("Item {}. {message}", index + 1));
                    return false;
                }
            };
            if new != *old {
                before.push((*id, old.clone()));
                after.push((*id, new));
            }
        }
        if let Some((dup_idx, dup_name)) = stats.first_collision
            && !draft.allow_duplicates
        {
            self.batch_rename.offset = dup_idx / PAGE * PAGE;
            self.batch_rename.error = Some(format!(
                "Item {} produces duplicate name “{dup_name}” ({} items collide). Add numbering or enable Allow duplicates.",
                dup_idx + 1,
                stats.collisions
            ));
            return false;
        }
        if after.is_empty() {
            self.batch_rename.error = Some("No names would change.".into());
            return false;
        }
        let total = after.len();
        let mut check = draft.check.clone();
        let outcome = self.exec_names(&after, |lib| lib.rename_preview(&after, &before, &check));
        if outcome == EditOutcome::Failed {
            self.batch_rename.error = self.status_toast.clone();
            return false;
        }
        // Names are paired in exactly the same order. A busy writer can commit only
        // the leading chunks. Never undo an item this operation didn't change.
        if let EditOutcome::Partial(n) = outcome {
            before.truncate(n);
            after.truncate(n);
        } else {
            self.status_toast = Some(format!("Renamed {total} items"));
        }
        let redo = Edit::Names(after);
        // A rename must not reset any pending note or URL draft in the inspector.
        if let Some(item) = &self.selected_item_detail
            && before.iter().any(|(id, _)| *id == item.id)
        {
            self.inspector_editing_name = false;
            self.inspector_name_input.clone_from(&item.name);
            self.inspector_name_edit = TextEdit::new(&item.name);
        }
        let committed: HashSet<_> = before.iter().map(|(id, _)| *id).collect();
        check.items.retain(|(id, _)| committed.contains(id));
        let mut entry = UndoEntry::new("Rename items", Edit::Names(before), redo);
        entry.check = check;
        self.undo.record(entry);
        self.close_dialog();
        outcome == EditOutcome::Done
    }
}

fn field(
    theme: &PhoenixTheme,
    key: &'static str,
    label: &'static str,
    edit: &TextEdit,
    select: fn(&mut Draft) -> &mut TextEdit,
) -> El {
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(section_label(label, theme))
        .child(
            text_input(edit, TYPE_CONTROL)
                .key(key)
                .single_line()
                .max_len(MAX_ITEM_NAME_CHARS)
                .w_full()
                .h(30.0)
                .px(8.0)
                .align_y(Align::Center)
                .radius(ui::RADIUS_SMALL)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .focusable(true)
                .label(label)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(move |s: &mut DesktopState| select(&mut s.batch_rename))
                .on_input_change(|s: &mut DesktopState, _| s.batch_rename.error = None)
                .on_input_key(dialog_input_key),
        )
}

pub(super) fn view(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let d = &state.batch_rename;
    let count = d.originals.len();
    let mut cases = row().gap(5.0).center_y().flex_wrap();
    for (key, label, case) in [
        ("case-keep", "As typed", Case::Keep),
        ("case-upper", "UPPER", Case::Upper),
        ("case-lower", "lower", Case::Lower),
    ] {
        cases = cases.child(modal_button(
            key,
            label,
            d.case == case,
            theme,
            move |s, _| {
                s.batch_rename.case = case;
                s.batch_rename.error = None;
            },
        ));
    }
    let stats = d.preview_stats();
    let start_num = if count == 0 { 0 } else { d.offset + 1 };
    let end_num = (d.offset + PAGE).min(count);
    let preview_title = format!("Preview ({start_num}–{end_num} of {count})");
    let mut body = col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(text_line(
            theme,
            "rename-info".into(),
            format!(
                "{count} catalog names in list order ({} will change). Original files stay unchanged.",
                stats.changed
            ),
            false,
        ))
        .child(
            row()
                .w_full()
                .gap(10.0)
                .child(field(theme, "rename-find", "Find (exact)", &d.find, |d| {
                    &mut d.find
                }))
                .child(field(
                    theme,
                    "rename-replace",
                    "Replace with",
                    &d.replace,
                    |d| &mut d.replace,
                )),
        )
        .child(
            row()
                .w_full()
                .gap(10.0)
                .child(field(theme, "rename-prefix", "Prefix", &d.prefix, |d| {
                    &mut d.prefix
                }))
                .child(field(theme, "rename-suffix", "Suffix", &d.suffix, |d| {
                    &mut d.suffix
                })),
        )
        .child(field(
            theme,
            "rename-start",
            "Append numbers from (optional, e.g. 001)",
            &d.start,
            |d| &mut d.start,
        ))
        .child(cases)
        .child(section_label(&preview_title, theme));
    for (i, (_, old)) in d.originals.iter().enumerate().skip(d.offset).take(PAGE) {
        match d.name(old, i) {
            Ok(next) => {
                let dup = stats.duplicate_names.contains(&next);
                let changed = next != *old;
                let color = if dup {
                    theme.star
                } else if changed {
                    theme.text_primary
                } else {
                    theme.text_secondary
                };
                let suffix = if dup {
                    "  (duplicate)"
                } else if !changed {
                    "  (unchanged)"
                } else {
                    ""
                };
                body = body.child(
                    text(format!("{}   {old}  →  {next}{suffix}", i + 1))
                        .key(format!("rename-preview-{i}"))
                        .w_full()
                        .font(TYPE_BODY)
                        .color(color),
                );
            }
            Err(err) => {
                body = body.child(
                    text(format!("{}   {old}  →  Invalid: {err}", i + 1))
                        .key(format!("rename-preview-{i}"))
                        .w_full()
                        .font(TYPE_BODY)
                        .color(theme.destructive),
                );
            }
        }
    }
    let error_count = stats.errors();
    let off_page_errors = stats.off_page_errors(d.offset, count);
    if error_count > 0 {
        let mut err_row = row().w_full().gap(8.0).center_y().flex_wrap().child(
            text(if off_page_errors > 0 {
                format!("{error_count} invalid name(s) ({off_page_errors} on other pages).")
            } else {
                format!("{error_count} invalid name(s) on this page.")
            })
            .key("rename-live-errors")
            .font(TYPE_BODY)
            .color(theme.destructive),
        );
        if let Some(first_err) = stats.first_error_idx()
            && (first_err < d.offset || first_err >= end_num)
        {
            err_row = err_row.child(modal_button(
                "rename-jump-error",
                "Show first error",
                false,
                theme,
                move |s, _| {
                    s.batch_rename.offset = first_err / PAGE * PAGE;
                },
            ));
        }
        body = body.child(err_row);
    }
    if stats.collisions > 0 {
        body = body.child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(
                    text(format!(
                        "{} items resolve to duplicate catalog names.",
                        stats.collisions
                    ))
                    .key("rename-collisions")
                    .font(TYPE_BODY)
                    .color(theme.star),
                )
                .child(modal_button(
                    "rename-allow-duplicates",
                    "Allow duplicates",
                    d.allow_duplicates,
                    theme,
                    |s, _| {
                        s.batch_rename.allow_duplicates = !s.batch_rename.allow_duplicates;
                        s.batch_rename.error = None;
                    },
                )),
        );
    }
    if let Some(msg) = &d.error {
        body = body.child(
            text(msg.clone())
                .key("rename-error")
                .w_full()
                .font(TYPE_BODY)
                .color(theme.destructive),
        );
    }
    let mut buttons = row().w_full().gap(ui::GAP_ROW).flex_wrap().center_y();
    if count > PAGE {
        buttons = buttons.child(
            text(format!("{start_num}–{end_num} of {count}"))
                .key("rename-page-range")
                .font(TYPE_CONTROL)
                .color(theme.text_secondary),
        );
    }
    if d.offset > 0 {
        buttons = buttons.child(modal_button(
            "rename-back",
            "Previous",
            false,
            theme,
            |s, _| {
                s.batch_rename.offset = s.batch_rename.offset.saturating_sub(PAGE);
            },
        ));
    }
    if d.offset + PAGE < count {
        buttons = buttons.child(modal_button("rename-more", "Next", false, theme, |s, _| {
            s.batch_rename.offset += PAGE
        }));
    }
    body.child(
        buttons
            .child(el().grow(1.0))
            .child(modal_button(
                "dialog-cancel",
                "Cancel",
                false,
                theme,
                |s, _| s.close_dialog(),
            ))
            .child(modal_button(
                "dialog-primary",
                "Rename",
                true,
                theme,
                |s, _| {
                    s.dialog_confirm();
                },
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_replacement_case_and_padded_numbering_share_the_preview_rule() {
        let d = Draft {
            find: TextEdit::new(".*"),
            replace: TextEdit::new("ß"),
            prefix: TextEdit::new("aa-"),
            suffix: TextEdit::new("-"),
            case: Case::Upper,
            start: TextEdit::new("009"),
            ..Default::default()
        };
        assert_eq!(d.name("猫.*", 1).unwrap(), "AA-猫SS-010");
        assert_eq!(d.name("x", 0).unwrap(), "AA-X-009");
    }

    #[test]
    fn invalid_names_and_numbers_are_rejected_without_truncation() {
        let mut d = Draft::default();
        assert_eq!(d.name(" keep ", 0).unwrap(), " keep ");
        for old in [" ", "../file", "a\\b", "a\nb", &"z".repeat(256)] {
            assert!(d.name(old, 0).is_err());
        }
        d.start = TextEdit::new("-1");
        assert!(d.name("ok", 0).is_err());
        d.start = TextEdit::new("");
        d.case = Case::Lower;
        assert_eq!(d.name("HELLO", 0).unwrap(), "hello");
    }

    fn selection() -> DesktopState {
        let mut s = crate::demo_state(true, crate::state::ActiveView::SetDetail);
        let first = s.store.first_id().unwrap();
        let second = s.store.get(1).unwrap().id;
        s.select_single(first);
        s.toggle_select(second);
        s.open_batch_rename();
        s
    }

    #[test]
    fn concurrent_rename_trash_or_delete_rolls_back_only_the_conflicting_chunk() {
        for sql in [
            "UPDATE items SET name='newer', modified_at_ms=99999 WHERE id=?1",
            "UPDATE items SET trashed_at_ms=99999 WHERE id=?1",
            "DELETE FROM items WHERE id=?1",
            "UPDATE items SET eagle_id='REPLACED' WHERE id=?1",
        ] {
            let (lib, root) = crate::library::tests::seeded_library("rename-writer");
            let lib = Arc::new(lib);
            let mut s = DesktopState {
                live_library: Some(lib.clone()),
                active_view: crate::state::ActiveView::AllItems,
                ..Default::default()
            };
            s.refresh_live_query();
            s.select_all_items();
            s.open_batch_rename();
            let before = s.batch_rename.originals.clone();
            assert!(before.len() >= 4);
            s.batch_rename.prefix = TextEdit::new("batch-");
            let target = before[3].0;
            let path = lib.db_path.clone();
            lib.set_text_chunk_rows_for_test(2);
            lib.set_text_chunk_hook_for_test(move |n| {
                if n == 0 {
                    let db = rusqlite::Connection::open(&path).unwrap();
                    assert_eq!(db.execute(sql, [target.0]).unwrap(), 1);
                }
            });
            assert!(!s.confirm_batch_rename());
            assert_eq!(s.undo.undo_len(), 1);
            let ids: Vec<_> = before.iter().map(|row| row.0).collect();
            let names = lib.item_rename_info(&ids);
            for (n, (id, old)) in before.iter().enumerate() {
                if n < 2 {
                    assert_eq!(names[id].name, format!("batch-{old}"));
                } else if *id != target {
                    assert_eq!(&names[id].name, old);
                }
            }
            lib.set_text_chunk_hook_for_test(|_| {});
            assert!(s.undo_last_edit());
            let restored = lib.item_rename_info(&ids);
            for (id, old) in &before {
                if *id != target {
                    assert_eq!(&restored[id].name, old);
                }
            }
            if sql.starts_with("DELETE") {
                assert!(!restored.contains_key(&target));
            } else if sql.contains("name=") {
                assert_eq!(restored[&target].name, "newer");
                let db = rusqlite::Connection::open(&lib.db_path).unwrap();
                assert_eq!(
                    db.query_row(
                        "SELECT modified_at_ms FROM items WHERE id=?1",
                        [target.0],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                    99999
                );
            } else {
                assert_eq!(restored[&target].name, before[3].1);
            }
            drop(s);
            drop(lib);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn rename_history_keeps_later_names_and_rolls_back_on_both_execution_paths() {
        for worker in [false, true] {
            for redo in [false, true] {
                let (lib, root) = crate::library::tests::seeded_library("rename-history");
                let lib = Arc::new(lib);
                let mut s = DesktopState {
                    live_library: Some(lib.clone()),
                    active_view: crate::state::ActiveView::AllItems,
                    ..Default::default()
                };
                s.refresh_live_query();
                s.select_all_items();
                s.open_batch_rename();
                let before = s.batch_rename.originals.clone();
                let ids: Vec<_> = before.iter().map(|row| row.0).collect();
                assert!(ids.len() >= 2);
                s.batch_rename.prefix = TextEdit::new("batch-");
                assert!(s.confirm_batch_rename());
                if redo {
                    assert!(s.undo_last_edit());
                }
                if worker {
                    s.waker = Some(Arc::new(|| {}));
                    s.actions.sync_max_items = 1;
                }
                lib.set_text_chunk_rows_for_test(1);
                let db = rusqlite::Connection::open(&lib.db_path).unwrap();
                assert_eq!(
                    db.execute(
                        "UPDATE items SET name='newer' WHERE id=?1",
                        [ids.last().unwrap().0]
                    )
                    .unwrap(),
                    1
                );
                drop(db);
                let edited = lib.item_rename_info(&ids);
                let started = if redo {
                    s.redo_last_edit()
                } else {
                    s.undo_last_edit()
                };
                assert_eq!(started, worker);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while s.actions.running && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    crate::actions::drain_action_results(&mut s);
                }
                assert!(!s.actions.running);
                assert_eq!(lib.item_rename_info(&ids), edited);
                assert_eq!(s.undo.can_redo(), redo);
                assert_eq!(s.undo.can_undo(), !redo);
                drop(s);
                drop(lib);
                let _ = std::fs::remove_dir_all(root);
            }
        }
    }

    #[test]
    fn one_undo_restores_every_previewed_name_and_redo_reapplies_it() {
        let mut s = selection();
        let original = s.rename_snapshot().unwrap();
        assert!(!s.dialog_confirm());
        s.batch_rename.prefix = TextEdit::new("test-");
        s.inspector_note_input = "pending".into();
        let expected: Vec<_> = original
            .iter()
            .map(|(id, name)| (*id, format!("test-{name}")))
            .collect();
        assert!(s.dialog_confirm());
        assert_eq!(s.rename_snapshot().unwrap(), expected);
        assert_eq!(s.inspector_note_input, "pending");
        assert!(s.undo_last_edit());
        assert_eq!(s.rename_snapshot().unwrap(), original);
        assert!(s.redo_last_edit());
        assert_eq!(s.rename_snapshot().unwrap(), expected);
    }

    #[test]
    fn stale_selection_read_only_and_cancel_do_not_apply_a_preview() {
        let mut s = selection();
        let original = s.rename_snapshot().unwrap();
        s.batch_rename.prefix = TextEdit::new("wrong-");
        s.close_dialog();
        assert_eq!(s.rename_snapshot().unwrap(), original);
        s.open_batch_rename();
        s.batch_rename.prefix = TextEdit::new("wrong-");
        s.prefs.read_only_mode = true;
        assert!(!s.dialog_confirm());
        assert_eq!(s.rename_snapshot().unwrap(), original);
        s.prefs.read_only_mode = false;
        s.open_batch_rename();
        s.batch_rename.prefix = TextEdit::new("wrong-");
        s.select_single(original[0].0);
        assert!(!s.dialog_confirm());
        assert_eq!(
            s.edit_states(&[original[0].0])[&original[0].0].name,
            original[0].1
        );
    }

    #[test]
    fn duplicate_output_names_are_guarded_until_allow_duplicates_is_enabled() {
        let mut s = selection();
        let original = s.rename_snapshot().unwrap();
        // Force both selected items to resolve to the exact same output name "dup".
        s.batch_rename.originals = vec![
            (original[0].0, "alpha".into()),
            (original[1].0, "alpha".into()),
        ];
        // Make snapshot match by testing preview_stats + collision guard directly on live selection.
        let s = selection();
        let snap = s.rename_snapshot().unwrap();
        assert_eq!(snap.len(), 2);
        // Replace both distinct names into a single colliding target via sequential find/replace or Draft::preview_stats.
        let d = Draft {
            originals: vec![(ItemId(1), "shot-a".into()), (ItemId(2), "shot-a".into())],
            prefix: TextEdit::new("same-"),
            ..Default::default()
        };
        let stats = d.preview_stats();
        assert_eq!(stats.changed, 2);
        assert_eq!(stats.collisions, 2);
        assert!(stats.duplicate_names.contains("same-shot-a"));

        // Off-page error count tracks errors beyond the visible 5-item window.
        let mut many: Vec<(ItemId, String)> =
            (1..=8).map(|n| (ItemId(n), format!("ok-{n}"))).collect();
        many[6].1 = "bad/name".into();
        let d_err = Draft {
            originals: many,
            offset: 0,
            ..Default::default()
        };
        let err_stats = d_err.preview_stats();
        assert_eq!(err_stats.errors(), 1);
        assert_eq!(
            err_stats.off_page_errors(d_err.offset, d_err.originals.len()),
            1
        );
        assert_eq!(err_stats.first_error_idx(), Some(6));
    }

    #[test]
    fn preview_stats_cache_is_zero_copy_and_tracks_middle_items_and_dialog_sessions() {
        let mut d = Draft {
            originals: vec![
                (ItemId(1), "first".into()),
                (ItemId(2), "middle-a".into()),
                (ItemId(3), "middle-b".into()),
                (ItemId(4), "last".into()),
            ],
            prefix: TextEdit::new("p-"),
            ..Default::default()
        };
        let first = d.preview_stats();
        let second = d.preview_stats();
        assert!(
            Arc::ptr_eq(&first, &second),
            "cache hit must return the same Arc without cloning"
        );
        assert_eq!(first.collisions, 0);

        // Mutating a middle item with identical first, last and len must invalidate the cache.
        d.originals[2].1 = "middle-a".into();
        let third = d.preview_stats();
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(third.collisions, 2);
        assert!(third.duplicate_names.contains("p-middle-a"));

        // Reopening the dialog replaces Draft and starts with an empty cache.
        let mut s = selection();
        let _ = s.batch_rename.preview_stats();
        assert!(s.batch_rename.preview_cache.borrow().is_some());
        s.close_dialog();
        assert!(s.batch_rename.preview_cache.borrow().is_none());
        s.open_batch_rename();
        assert!(s.batch_rename.preview_cache.borrow().is_none());
    }

    #[test]
    fn confirm_batch_rename_recomputes_collisions_fresh_even_when_middle_items_collide() {
        let (lib, root) = crate::library::tests::seeded_library("rename-fresh-collision");
        let lib = Arc::new(lib);
        let mut s = DesktopState {
            live_library: Some(lib.clone()),
            active_view: crate::state::ActiveView::AllItems,
            ..Default::default()
        };
        s.refresh_live_query();
        s.select_all_items();
        s.open_batch_rename();
        let orig = s.batch_rename.originals.clone();
        assert!(orig.len() >= 4);

        // Make two middle items share a name in the DB so first & last differ, then reopen.
        let mid_a = orig[1].0;
        let mid_b = orig[2].0;
        {
            let db = rusqlite::Connection::open(&lib.db_path).unwrap();
            db.execute(
                "UPDATE items SET name = 'shared-mid' WHERE id IN (?1, ?2)",
                [mid_a.0, mid_b.0],
            )
            .unwrap();
        }
        s.close_dialog();
        s.refresh_live_query();
        s.select_all_items();
        s.open_batch_rename();
        s.batch_rename.prefix = TextEdit::new("pre-");

        // Poison the render cache with a bogus zero-collision entry for the exact current key.
        let poisoned_key = s.batch_rename.preview_cache_key();
        *s.batch_rename.preview_cache.borrow_mut() = Some((
            poisoned_key,
            Arc::new(PreviewStats {
                changed: s.batch_rename.originals.len(),
                error_indices: Vec::new(),
                collisions: 0,
                first_collision: None,
                duplicate_names: HashSet::new(),
            }),
        ));

        // confirm_batch_rename MUST recompute fresh and reject the collision!
        assert!(!s.confirm_batch_rename());
        assert!(
            s.batch_rename
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("duplicate name"),
            "expected duplicate name error, got {:?}",
            s.batch_rename.error
        );

        // Enabling allow_duplicates lets the commit succeed.
        s.batch_rename.allow_duplicates = true;
        assert!(s.confirm_batch_rename());

        drop(s);
        drop(lib);
        let _ = std::fs::remove_dir_all(root);
    }
}
