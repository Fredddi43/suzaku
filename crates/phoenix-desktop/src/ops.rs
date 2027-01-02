//! Desktop library operations: recorded (undoable) item edits, folder and tag management, trash,
//! import and export. The library layer ([`crate::library`]) does the SQLite work; this layer
//! keeps the in-memory state (resident rows, inspector detail, folder tree, counters, history)
//! in step with it and tells the user what happened.

pub(crate) mod image_export;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use phoenix_core::{FolderId, ItemId, TagAssignment, TagGroupId, TagId, now_ms};
use rune::{FileDialogOptions, Tx};

use crate::dialogs::Dialog;
use crate::library::{FolderDeleteMode, ImportReport, ItemEditState, LibraryCounts};
use crate::state::{ActiveView, AuxDelivery, DesktopState, TagDisplayInfo};
use crate::undo::{Edit, SmartFolderSnapshot, UndoEntry};

/// Batches above this many items still run, but are not recorded for Undo: reading the previous
/// value of every item first would cost more than the edit itself.
pub const UNDO_MAX_ITEMS: usize = 20_000;

/// What an export writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    /// Copies of the original files into a folder.
    Files,
    /// Re-encoded stills only. No original-file fallback.
    Images(image_export::Options),
    /// Metadata as RFC 4180 CSV.
    Csv,
    /// A Markdown catalog.
    Markdown,
    /// A new Eagle `.library` (metadata, folder tree and copies of the originals).
    EagleLibrary,
    /// A `.eaglepack` ZIP archive (originals, thumbnails, metadata, comments and folder tree).
    EaglePack,
}

/// Finished background work, delivered through the aux inbox.
pub enum TaskDone {
    Import {
        report: Box<ImportReport>,
        folder: Option<FolderId>,
    },
    Export {
        message: String,
    },
    /// A custom thumbnail or video cover frame finished writing/resetting on disk and in SQLite.
    ThumbnailUpdated {
        item_id: ItemId,
        old_path: Option<PathBuf>,
        new_path: Option<PathBuf>,
        message: String,
        undo: Option<
            Box<(
                String,
                crate::undo::ThumbnailSnapshot,
                crate::undo::ThumbnailSnapshot,
            )>,
        >,
    },
    /// The worker thread panicked before it could report: frees the busy flag.
    Aborted {
        message: String,
    },
}

/// Held by an import / export worker thread. If the thread unwinds (a panic) before
/// [`TaskGuard::finish`], dropping the guard delivers [`TaskDone::Aborted`], so `task_busy` and
/// the progress banner can never stay set forever.
struct TaskGuard {
    inbox: Arc<Mutex<Vec<AuxDelivery>>>,
    waker: rune::Waker,
    finished: bool,
}

impl TaskGuard {
    fn new(inbox: Arc<Mutex<Vec<AuxDelivery>>>, waker: rune::Waker) -> Self {
        Self {
            inbox,
            waker,
            finished: false,
        }
    }

    /// Delivers the real result and disarms the guard.
    fn finish(mut self, done: TaskDone) {
        self.finished = true;
        self.deliver(done);
    }

    fn deliver(&self, done: TaskDone) {
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(AuxDelivery::Task(done));
        (self.waker)();
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.deliver(TaskDone::Aborted {
                message: "The import or export stopped unexpectedly".to_string(),
            });
        }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn group_digits(n: usize) -> String {
    crate::sidebar::format_count(u32::try_from(n).unwrap_or(u32::MAX))
}

/// How [`DesktopState::exec_edit_outcome`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditOutcome {
    /// Every row was written and patched.
    Done,
    /// Nothing was written (the toast says why).
    Failed,
    /// A batch of this many leading rows was written before a later chunk failed (a busy
    /// library): they are in the database and patched into the visible rows.
    Partial(usize),
}

impl EditOutcome {
    /// A batch that stopped after `written` rows.
    fn stopped(written: usize) -> Self {
        if written == 0 {
            Self::Failed
        } else {
            Self::Partial(written)
        }
    }
}

/// The quick toast after (un)favoriting `n` items.
fn favourite_toast(fav: bool, n: usize) -> String {
    match (fav, n) {
        (true, 1) => "Added to favorites".to_string(),
        (false, 1) => "Removed from favorites".to_string(),
        (true, n) => format!("Added {n} items to favorites"),
        (false, n) => format!("Removed {n} items from favorites"),
    }
}

impl DesktopState {
    // ── Selection ────────────────────────────────────────────────────────────────────────

    /// Snapshot the current membership without sorting or looking up list positions.
    pub(crate) fn unordered_selection(&self) -> Vec<ItemId> {
        if self.multi_selection.is_empty() {
            self.selected_item.into_iter().collect()
        } else {
            self.multi_selection.iter().copied().collect()
        }
    }

    /// The items an action applies to: the multi-selection, else the primary selection, in list
    /// order (id order past 50,000 items, where ranking every id would cost too much).
    pub fn selection_ids(&self) -> Vec<ItemId> {
        let mut ids = self.unordered_selection();
        if ids.len() <= 50_000 {
            ids.sort_by_key(|id| (self.store.index_of(*id).unwrap_or(usize::MAX), id.0));
        } else {
            ids.sort_by_key(|id| id.0);
        }
        ids
    }

    /// How many items an action would apply to: O(1), safe to call every frame (unlike
    /// [`Self::selection_ids`], which collects and sorts the selection).
    pub fn selection_count(&self) -> usize {
        if self.multi_selection.is_empty() {
            usize::from(self.selected_item.is_some())
        } else {
            self.multi_selection.len()
        }
    }

    // ── History ──────────────────────────────────────────────────────────────────────────

    /// Records a step; the next Undo runs `undo`, the next Redo runs `redo`.
    pub fn record_undo(&mut self, label: impl Into<String>, undo: Edit, redo: Edit) {
        let mut entry = UndoEntry::new(label, undo, redo);
        entry.check = self.step_check(&entry.undo);
        self.undo.record(entry);
    }

    /// Who the rows `edit` names are now (nothing to check without a library).
    fn step_check(&self, edit: &Edit) -> crate::undo::StepCheck {
        self.live_library
            .as_ref()
            .map(|lib| lib.step_check(edit))
            .unwrap_or_default()
    }

    /// A step ran: it moves to the other stack, checked against the rows its next run names.
    pub(crate) fn finish_history_step(&mut self, mut entry: UndoEntry, undo: bool) {
        // Renames cannot change identity. A post-commit read could capture a
        // replacement item and accidentally authorize a subsequent redo against it.
        if !matches!(entry.undo, Edit::Names(_) | Edit::Name(..)) {
            entry.check = self.step_check(if undo { &entry.redo } else { &entry.undo });
        }
        if undo {
            self.undo.finish_undo(entry);
        } else {
            self.undo.finish_redo(entry);
        }
        self.invalidate_multi_meta();
    }

    /// A step failed when it ran, with `error` (already in the toast when `None`). It goes
    /// back on top for another try: a run-time failure is usually passing (a busy library,
    /// another process's lock), and the lasting ones (a taken name, a vanished or replaced
    /// row, a move into its own subfolder) are caught by [`Self::drop_if_history_conflicts`]
    /// before a step runs. A multi-part step that stopped half way is safe to run again: every
    /// part sets values (or rows) rather than adding to them, and a part that recreates rows
    /// (an import's folders) runs last, so a retry never finds its own rows in the way.
    pub(crate) fn history_step_failed(
        &mut self,
        entry: UndoEntry,
        undo: bool,
        error: Option<String>,
    ) {
        if let Some(e) = error {
            let verb = if undo { "undo" } else { "redo" };
            self.status_toast = Some(format!("Could not {verb}: {e}"));
        }
        if undo {
            self.undo.restore_undo(entry);
        } else {
            self.undo.restore_redo(entry);
        }
    }

    /// Drops `entry` and every step below it on its stack, with a toast saying why.
    fn drop_history_step(&mut self, entry: UndoEntry, undo: bool, reason: &str) {
        let label = entry.label.clone();
        let gone = self.undo.discard_with_older(entry, undo);
        let reason = reason.trim_end_matches('.');
        let removed = if gone > 1 {
            format!(
                "It and the {} below it were removed from the history.",
                plural(gone - 1, "older step", "older steps")
            )
        } else {
            "It was removed from the history.".to_string()
        };
        self.status_toast_filter = None;
        self.status_toast = Some(format!(
            "Can't {} “{label}”: {reason}. {removed}",
            if undo { "undo" } else { "redo" },
        ));
    }

    /// The previous editable values of `ids`: from the database when live, else from the
    /// resident rows / inspector detail (demo and headless runs).
    pub(crate) fn edit_states(&self, ids: &[ItemId]) -> HashMap<ItemId, ItemEditState> {
        if let Some(lib) = &self.live_library {
            return lib.item_edit_states(ids);
        }
        let mut out = HashMap::new();
        for id in ids {
            let detail = self.selected_item_detail.as_ref().filter(|d| d.id == *id);
            let row = self.store.get_by_id(*id);
            let (Some(name), Some(rating), Some(favourite), Some(seen)) = (
                detail
                    .map(|d| d.name.clone())
                    .or(row.map(|r| r.name.clone())),
                detail.map(|d| d.rating).or(row.map(|r| r.rating)),
                detail.map(|d| d.favourite).or(row.map(|r| r.favourite)),
                detail.map(|d| d.seen).or(row.map(|r| r.seen)),
            ) else {
                continue;
            };
            out.insert(
                *id,
                ItemEditState {
                    id: *id,
                    rating,
                    favourite,
                    seen,
                    name,
                    annotation: detail.and_then(|d| d.annotation.clone()),
                    url: detail.and_then(|d| d.url.clone()),
                    trashed_at_ms: detail.and_then(|d| d.trashed_at_ms),
                },
            );
        }
        out
    }

    /// Takes the last recorded edit back. `true` when something was undone.
    pub fn undo_last_edit(&mut self) -> bool {
        self.cancel_board_crop();
        if self.actions.running {
            // The run (or a big Undo) is still writing: its undo step does not exist yet.
            self.status_toast = Some("Wait for the running action to finish".to_string());
            return false;
        }
        if self.undo.can_undo() && self.reject_if_item_edit_blocked("undo") {
            return false;
        }
        let Some(entry) = self.undo.take_undo() else {
            self.status_toast = Some("Nothing to undo".to_string());
            return false;
        };
        let Some(entry) = self.drop_if_history_conflicts(entry, true) else {
            return false;
        };
        // A big entry runs on a worker so the window never freezes; the result is folded in
        // from `on_poll`.
        let Some(mut entry) = self.start_history_on_worker(entry, true) else {
            return true;
        };
        self.fresh_inverse = None;
        if self.exec_history_edit(&entry.undo, &entry.redo, &entry.check) {
            // The inspector's text fields show the restored text (typing never resyncs them).
            self.resync_inspector_editors();
            self.status_toast = Some(format!("Undid: {}", entry.label));
            match self.fresh_inverse.take() {
                Some(Some(redo)) => entry.redo = redo,
                Some(None) => {
                    self.undo.discard(entry);
                    self.undo_cannot_follow_unrecorded_edit();
                    return true;
                }
                None => {}
            }
            self.finish_history_step(entry, true);
            true
        } else {
            self.fresh_inverse = None;
            self.history_step_failed(entry, true, None);
            false
        }
    }

    /// Checks a step taken off a stack against the library before it runs (it was recorded
    /// earlier, maybe before a restart or an Eagle sync): its rows must still be there and
    /// still be the same rows. A step that no longer fits is dropped from the history with
    /// every step below it (each of those expects the state this one would have restored),
    /// with a toast saying why; `None` then.
    fn drop_if_history_conflicts(&mut self, entry: UndoEntry, undo: bool) -> Option<UndoEntry> {
        let edit = if undo { &entry.undo } else { &entry.redo };
        if let Edit::BoardItems { board_id, .. } = edit {
            let expected = if undo { &entry.redo } else { &entry.undo };
            let current = self.board.boards.iter().find(|b| &b.id == board_id);
            if !matches!((current, expected),
                (Some(board), Edit::BoardItems {board_id: prior, items})
                if prior == board_id && board.items == items.0)
            {
                self.drop_history_step(entry, undo, "that moodboard changed or was removed");
                return None;
            }
        }
        // A sync can recreate the preset after a delete. Treat a collision as stale:
        // a no-op restore would otherwise give Redo permission to delete the new preset.
        if let Edit::RestoreSmartFolder { preset, .. } = edit
            && self.smart_folders.iter().any(|p| p.id == preset.0.id)
        {
            self.drop_history_step(entry, undo, "that Smart Folder already exists");
            return None;
        }
        let reason = self
            .live_library
            .as_ref()
            .and_then(|lib| lib.undo_conflict(edit, &entry.check));
        let Some(reason) = reason else {
            return Some(entry);
        };
        self.drop_history_step(entry, undo, &reason);
        None
    }

    /// Does the last undone edit again. `true` when something was redone.
    pub fn redo_last_edit(&mut self) -> bool {
        self.cancel_board_crop();
        if self.actions.running {
            self.status_toast = Some("Wait for the running action to finish".to_string());
            return false;
        }
        if self.undo.can_redo() && self.reject_if_item_edit_blocked("redo") {
            return false;
        }
        let Some(entry) = self.undo.take_redo() else {
            self.status_toast = Some("Nothing to redo".to_string());
            return false;
        };
        let Some(entry) = self.drop_if_history_conflicts(entry, false) else {
            return false;
        };
        let Some(mut entry) = self.start_history_on_worker(entry, false) else {
            return true;
        };
        self.fresh_inverse = None;
        if self.exec_history_edit(&entry.redo, &entry.undo, &entry.check) {
            self.resync_inspector_editors();
            self.status_toast = Some(format!("Redid: {}", entry.label));
            match self.fresh_inverse.take() {
                Some(Some(undo)) => entry.undo = undo,
                Some(None) => {
                    // Done again, but too large to keep for another Undo.
                    self.undo.discard(entry);
                    self.undo_cannot_follow_unrecorded_edit();
                    return true;
                }
                None => {}
            }
            self.finish_history_step(entry, false);
            true
        } else {
            self.fresh_inverse = None;
            self.history_step_failed(entry, false, None);
            false
        }
    }

    /// [`Self::persist`] for a chunked text batch of `total` rows: returns how many leading rows
    /// were written and whether all of them were. A batch that stopped half way says so in the
    /// toast ("Only 2,000 of 10,000 changes were saved …") instead of claiming nothing was saved.
    fn persist_text_batch(
        &mut self,
        total: usize,
        write: impl FnOnce(&crate::library::LiveLibrary) -> (usize, phoenix_core::Result<()>),
    ) -> (usize, bool) {
        if self.reject_if_item_edit_blocked("edit the library") {
            return (0, false);
        }
        let Some(lib) = self.live_library.clone() else {
            return (total, true);
        };
        let (written, result) = write(&lib);
        match result {
            Ok(()) => (total, true),
            Err(e) => {
                self.status_toast = Some(if written == 0 {
                    format!("Could not save: {e}")
                } else {
                    format!(
                        "Only {} of {} changes were saved: {e}",
                        group_digits(written),
                        group_digits(total)
                    )
                });
                (written, false)
            }
        }
    }

    fn exec_history_edit(
        &mut self,
        edit: &Edit,
        previous: &Edit,
        check: &crate::undo::StepCheck,
    ) -> bool {
        match (edit, previous) {
            (
                Edit::BoardItems { board_id, items },
                Edit::BoardItems {
                    board_id: prior_id,
                    items: expected,
                },
            ) if board_id == prior_id => {
                self.apply_board_items_snapshot(board_id, &expected.0, &items.0)
            }
            (Edit::Names(pairs), Edit::Names(expected)) => {
                self.exec_names(pairs, |lib| lib.rename_history(pairs, expected, check))
                    == EditOutcome::Done
            }
            (Edit::Name(id, name), Edit::Name(old_id, old)) => {
                let pairs = [(*id, name.clone())];
                self.exec_names(&pairs, |lib| {
                    lib.rename_history(&pairs, &[(*old_id, old.clone())], check)
                }) == EditOutcome::Done
            }
            _ => self.exec_edit(edit),
        }
    }

    pub(crate) fn exec_names(
        &mut self,
        pairs: &[(ItemId, String)],
        write: impl FnOnce(&crate::library::LiveLibrary) -> (usize, phoenix_core::Result<()>),
    ) -> EditOutcome {
        if self.reject_if_action_worker_busy() {
            return EditOutcome::Failed;
        }
        let (written, ok) = self.persist_text_batch(pairs.len(), write);
        for (id, name) in &pairs[..written] {
            self.patch_item(*id, |s| s.name.clone_from(name));
            if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == *id) {
                d.name.clone_from(name);
            }
        }
        if written > 0 {
            self.invalidate_board_item_metadata_only();
        }
        if ok {
            EditOutcome::Done
        } else {
            EditOutcome::stopped(written)
        }
    }

    /// Persists `edit` and patches every in-memory copy (resident rows, inspector detail, folder
    /// counters). Never records history. `false` (with a toast) when the write failed.
    pub fn exec_edit(&mut self, edit: &Edit) -> bool {
        self.exec_edit_outcome(edit) == EditOutcome::Done
    }

    /// [`Self::exec_edit`] that tells a batch stopped half way (a busy library) from one that
    /// wrote nothing: the written rows are patched into the visible rows and the open inspector
    /// either way, and a [`EditOutcome::Partial`] caller records what was applied.
    pub(crate) fn exec_edit_outcome(&mut self, edit: &Edit) -> EditOutcome {
        if self.reject_if_action_worker_busy() {
            return EditOutcome::Failed;
        }
        match edit {
            Edit::Rating(pairs) => {
                if !self.persist(|lib| lib.set_ratings(pairs)) {
                    return EditOutcome::Failed;
                }
                for (id, rating) in pairs {
                    let rating = *rating;
                    self.patch_item(*id, |s| s.rating = rating);
                    if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == *id) {
                        d.rating = rating;
                    }
                }
            }
            Edit::Favourite(pairs) => {
                if !self.persist(|lib| lib.set_favourites(pairs)) {
                    return EditOutcome::Failed;
                }
                for (id, fav) in pairs {
                    let fav = *fav;
                    self.patch_item(*id, |s| s.favourite = fav);
                    if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == *id) {
                        d.favourite = fav;
                    }
                }
            }
            Edit::Seen(pairs) => {
                if !self.persist(|lib| lib.set_seens(pairs)) {
                    return EditOutcome::Failed;
                }
                for (id, seen) in pairs {
                    let seen = *seen;
                    self.patch_item(*id, |s| s.seen = seen);
                    if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == *id) {
                        d.seen = seen;
                    }
                }
            }
            Edit::Name(id, name) => {
                if !self.persist(|lib| lib.set_name(*id, name)) {
                    return EditOutcome::Failed;
                }
                let renamed = name.clone();
                self.patch_item(*id, |s| s.name = renamed);
                if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == *id) {
                    d.name.clone_from(name);
                }
                self.invalidate_board_item_metadata_only();
            }
            Edit::Annotation(id, note) => {
                if !self.persist(|lib| lib.set_annotation(*id, note.as_deref())) {
                    return EditOutcome::Failed;
                }
                // Every route to a note (edit, undo, redo) lands here: the tiles' cached notes
                // and any fetch still in flight are stale now.
                self.annotations.clear();
                if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == *id) {
                    d.annotation.clone_from(note);
                }
            }
            Edit::Url(id, url) => {
                if !self.persist(|lib| lib.set_url(*id, url.as_deref())) {
                    return EditOutcome::Failed;
                }
                if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == *id) {
                    d.url.clone_from(url);
                }
            }
            Edit::Names(pairs) => {
                return self.exec_names(pairs, |lib| lib.set_names_batch_partial(pairs));
            }
            Edit::Annotations(pairs) => {
                let (written, ok) = self.persist_text_batch(pairs.len(), |lib| {
                    lib.set_annotations_batch_partial(pairs)
                });
                if written > 0 {
                    self.annotations.clear();
                    self.invalidate_multi_meta();
                }
                if let Some(d) = self.selected_item_detail.as_mut()
                    && let Some((_, note)) = pairs[..written].iter().find(|(id, _)| *id == d.id)
                {
                    d.annotation.clone_from(note);
                }
                if !ok {
                    return EditOutcome::stopped(written);
                }
            }
            Edit::Urls(pairs) => {
                let (written, ok) =
                    self.persist_text_batch(pairs.len(), |lib| lib.set_urls_batch_partial(pairs));
                if written > 0 {
                    self.invalidate_multi_meta();
                }
                if let Some(d) = self.selected_item_detail.as_mut()
                    && let Some((_, url)) = pairs[..written].iter().find(|(id, _)| *id == d.id)
                {
                    d.url.clone_from(url);
                }
                if !ok {
                    return EditOutcome::stopped(written);
                }
            }
            Edit::ReviewedTags { batch, add } => {
                let mut updates = HashMap::new();
                if !self.persist(|lib| {
                    updates = lib.apply_reviewed_tags(batch, *add)?.vocabulary;
                    Ok(())
                }) {
                    return EditOutcome::Failed;
                }
                for (id, name) in updates {
                    if *add {
                        self.tag_catalog.insert(
                            id,
                            TagDisplayInfo {
                                name,
                                group: "General".into(),
                            },
                        );
                    } else {
                        self.tag_catalog.remove(&id);
                    }
                }
                self.refresh_reviewed_tags();
            }
            Edit::AddTag { ids, tag } => {
                let stamp = now_ms();
                if !self.persist(|lib| lib.batch_add_tag_id(ids, *tag, stamp)) {
                    return EditOutcome::Failed;
                }
                self.sync_selected_detail();
                self.refresh_tag_recursive_counts();
            }
            Edit::RemoveTag { ids, tag } => {
                if !self.persist(|lib| lib.batch_remove_tag(ids, *tag)) {
                    return EditOutcome::Failed;
                }
                self.sync_selected_detail();
                self.refresh_tag_recursive_counts();
            }
            Edit::AddToFolder { ids, folder } => {
                let present = self
                    .live_library
                    .as_ref()
                    .map_or_else(HashSet::new, |lib| lib.items_in_folder(ids, *folder));
                if !self.persist(|lib| lib.add_items_to_folder(ids, *folder)) {
                    return EditOutcome::Failed;
                }
                self.adjust_folder_counts(
                    *folder,
                    (ids.len() - present.len().min(ids.len())) as i64,
                );
                self.after_membership_change(&[*folder]);
            }
            Edit::RemoveFromFolder { ids, folder } => {
                let present = self
                    .live_library
                    .as_ref()
                    .map_or(ids.len(), |lib| lib.items_in_folder(ids, *folder).len());
                if !self.persist(|lib| lib.remove_items_from_folder(ids, *folder)) {
                    return EditOutcome::Failed;
                }
                self.adjust_folder_counts(*folder, -(present as i64));
                self.after_membership_change(&[*folder]);
            }
            Edit::FolderPositions { folder, positions } => {
                if !self.persist(|lib| lib.set_folder_item_positions(*folder, positions)) {
                    return EditOutcome::Failed;
                }
                self.refresh_live_query();
                self.touch_folder_tree();
            }
            Edit::Trash(ids) => {
                let stamp = now_ms();
                if !self.persist(|lib| lib.batch_move_to_trash(ids, stamp)) {
                    return EditOutcome::Failed;
                }
                self.finish_items_trashed(&ids.iter().copied().collect());
                if self.trash_view {
                    // The Trash view LISTS trashed items: undoing a restore must bring them back.
                    self.refresh_live_query();
                }
                self.sync_selected_detail();
                self.refresh_counts();
            }
            Edit::Restore(ids) => {
                if !self.persist(|lib| lib.restore_from_trash(ids)) {
                    return EditOutcome::Failed;
                }
                if self.live_library.is_none() {
                    self.restore_demo_rows(ids);
                }
                self.refresh_live_query();
                self.refresh_counts();
            }
            Edit::RenameFolder(id, name) => {
                if !self.persist(|lib| lib.rename_folder(*id, name)) {
                    return EditOutcome::Failed;
                }
                self.tree_generation = self.tree_generation.wrapping_add(1);
                if let Some(folder) = self.folders.iter_mut().find(|f| f.id == *id) {
                    folder.name.clone_from(name);
                }
                self.touch_folder_tree();
            }
            Edit::Image(id, edit) => {
                // Never write (or undo into) edits while the stored ones cannot be read.
                if !self.ensure_edits_readable() {
                    return EditOutcome::Failed;
                }
                if !self.persist(|lib| lib.set_item_edit(*id, *edit)) {
                    return EditOutcome::Failed;
                }
                match edit.filter(|e| !e.is_identity()) {
                    Some(edit) => {
                        self.item_edits.insert(*id, edit);
                    }
                    None => {
                        self.item_edits.remove(id);
                    }
                }
            }
            Edit::Thumbnail(id, snap) => {
                if self.reject_if_item_locked(*id, "undo or redo a thumbnail change") {
                    return EditOutcome::Failed;
                }
                let mut updated = None;
                if !self.persist(|lib| {
                    updated = Some(lib.restore_thumbnail_snapshot(*id, snap)?);
                    Ok(())
                }) {
                    return EditOutcome::Failed;
                }
                if let Some(updated) = updated {
                    self.apply_thumbnail_ui_update(
                        updated.item_id,
                        updated.old_path.as_ref(),
                        updated.new_path,
                    );
                }
            }
            Edit::RenameTag(id, name) => {
                if !self.persist(|lib| lib.rename_tag(*id, name)) {
                    return EditOutcome::Failed;
                }
                self.after_tag_structure_change();
            }
            Edit::ReparentTag { id, parent } => {
                if !self.persist(|lib| lib.reparent_tag(*id, *parent)) {
                    return EditOutcome::Failed;
                }
                if let Some(p) = parent {
                    self.sidebar_tags_expanded.insert(*p);
                }
                self.after_tag_structure_change();
            }
            Edit::DeleteTag(id) => {
                let mut snapshot = None;
                if !self.persist(|lib| {
                    snapshot = lib.delete_tag_for_undo(*id)?.1;
                    Ok(())
                }) {
                    return EditOutcome::Failed;
                }
                self.drop_tag_from_filter(*id);
                self.after_tag_structure_change();
                self.fresh_inverse = Some(snapshot.map(Edit::RestoreTag));
            }
            Edit::RestoreTag(snapshot) => {
                if !self.persist(|lib| lib.restore_tag(snapshot)) {
                    return EditOutcome::Failed;
                }
                self.after_tag_structure_change();
            }
            Edit::MergeTag { from, into } => {
                let mut unmerge = None;
                if !self.persist(|lib| {
                    unmerge = lib.merge_tags(*from, *into)?.undo;
                    Ok(())
                }) {
                    return EditOutcome::Failed;
                }
                self.drop_tag_from_filter(*from);
                self.after_tag_structure_change();
                self.fresh_inverse = Some(unmerge.map(|unmerge| Edit::UnmergeTag {
                    unmerge,
                    into: *into,
                }));
            }
            Edit::UnmergeTag { unmerge, into } => {
                if !self.persist(|lib| lib.unmerge_tag(unmerge, *into)) {
                    return EditOutcome::Failed;
                }
                self.after_tag_structure_change();
            }
            Edit::MoveFolder {
                id,
                parent,
                sort_order,
            } => {
                if !self.persist(|lib| lib.move_folder_at(*id, *parent, *sort_order)) {
                    return EditOutcome::Failed;
                }
                self.reload_library_metadata();
                if let Some(parent) = parent {
                    self.sidebar_expanded.insert(*parent);
                    self.touch_folder_tree();
                }
            }
            Edit::DeleteFolder { id, mode } => {
                let parent = self.folder(*id).and_then(|f| f.parent_id);
                let Some(lib) = self.live_library.clone() else {
                    self.folders.retain(|f| f.id != *id);
                    self.touch_folder_tree();
                    return EditOutcome::Done;
                };
                if self.reject_if_item_edit_blocked("delete a folder") {
                    return EditOutcome::Failed;
                }
                let report = match lib.delete_folder(*id, *mode) {
                    Ok(report) => report,
                    Err(e) => {
                        self.status_toast = Some(format!("Could not delete folder: {e}"));
                        return EditOutcome::Failed;
                    }
                };
                self.mirror_folders_removed(&report.removed, parent);
                self.fresh_inverse = Some(report.snapshots.map(|folders| Edit::RestoreFolders {
                    folders,
                    children: report.moved_children.clone(),
                }));
            }
            Edit::RestoreFolders { folders, children } => {
                if !self.persist(|lib| lib.restore_folders(folders, children)) {
                    return EditOutcome::Failed;
                }
                self.reload_library_metadata();
                self.refresh_live_query();
            }
            Edit::UndoImport { items, folders } => {
                if !items.is_empty() && !self.exec_edit(&Edit::Trash(items.clone())) {
                    return EditOutcome::Failed;
                }
                let mut removed = Vec::new();
                if !self.persist(|lib| {
                    removed = lib.remove_import_folders(folders, items)?;
                    Ok(())
                }) {
                    return EditOutcome::Failed;
                }
                if !removed.is_empty() {
                    let ids: Vec<FolderId> = removed.iter().map(|f| f.id).collect();
                    let parent = removed.last().and_then(|f| f.parent);
                    self.mirror_folders_removed(&ids, parent);
                }
                self.fresh_inverse = Some(Some(Edit::RedoImport {
                    items: items.clone(),
                    folders: removed,
                }));
            }
            Edit::RedoImport { items, folders } => {
                // Items first: taking them out of the Trash is safe to repeat, while recreated
                // folders would make a retry of this step look stale (their ids taken). The
                // folders then get their memberships back in their own transaction.
                if !items.is_empty() && !self.exec_edit(&Edit::Restore(items.clone())) {
                    return EditOutcome::Failed;
                }
                if !self.persist(|lib| lib.restore_folders(folders, &[])) {
                    return EditOutcome::Failed;
                }
                if !folders.is_empty() {
                    self.reload_library_metadata();
                    self.refresh_live_query();
                }
            }
            Edit::Comment {
                item,
                comment_id,
                value,
            } => {
                if !self.exec_comment_edit(*item, comment_id, value.as_deref()) {
                    return EditOutcome::Failed;
                }
            }
            Edit::RestoreSmartFolder { index, preset } => {
                if self.smart_folders.iter().any(|p| p.id == preset.0.id) {
                    return EditOutcome::Done;
                }
                let before = self.smart_folders.clone();
                let at = (*index).min(self.smart_folders.len());
                self.smart_folders.insert(at, (*preset.0).clone());
                if !self.commit_smart_folders(before) {
                    return EditOutcome::Failed;
                }
            }
            Edit::DeleteSmartFolder(id) => {
                let Some(index) = self.smart_folders.iter().position(|p| &p.id == id) else {
                    return EditOutcome::Done;
                };
                let before = self.smart_folders.clone();
                let removed = self.smart_folders.remove(index);
                if !self.commit_smart_folders(before) {
                    return EditOutcome::Failed;
                }
                // A rename or reorder after Undo must survive the next Redo / Undo.
                self.fresh_inverse = Some(Some(Edit::RestoreSmartFolder {
                    index,
                    preset: SmartFolderSnapshot::new(removed),
                }));
                // Only once the delete is stored: a failed one leaves the open preset open.
                if self.active_smart_folder.as_deref() == Some(id.as_str()) {
                    self.active_smart_folder = None;
                }
            }
            Edit::SmartFolderFilter(preset) => {
                let Some(index) = self.smart_folders.iter().position(|p| p.id == preset.0.id)
                else {
                    return EditOutcome::Done;
                };
                let before = self.smart_folders.clone();
                let name = std::mem::take(&mut self.smart_folders[index].name);
                self.smart_folders[index] = crate::state::SmartFolderPreset {
                    name,
                    ..(*preset.0).clone()
                };
                if !self.commit_smart_folders(before) {
                    return EditOutcome::Failed;
                }
            }
            // Board snapshots require the matching prior state from exec_history_edit.
            Edit::BoardItems { .. } => return EditOutcome::Failed,
            Edit::Many(edits) => {
                // Each step is its own idempotent database transaction (folder deletion itself
                // is one transaction in `delete_folder`). Stop at the first failure instead of
                // applying later steps on top of a half-applied state: the entry stays on the
                // stack, so Undo / Redo can simply be tried again.
                for edit in edits {
                    if !self.exec_edit(edit) {
                        return EditOutcome::Failed;
                    }
                }
                return EditOutcome::Done;
            }
        }
        self.invalidate_multi_meta();
        EditOutcome::Done
    }

    /// Refreshes the inspector's text fields after an edit changed the selected item's text.
    pub(crate) fn resync_inspector_editors(&mut self) {
        if let Some(item) = self.selected_item_detail.clone() {
            self.sync_inspector_editors_from(&item);
        }
    }

    /// Brings every in-memory copy up to date after an assistant change set was applied or
    /// undone through the op log ([`crate::library::LiveLibrary::apply_change_set`]), writes
    /// that bypass [`Self::exec_edit`]: the visible rows and the inspector are re-read, the
    /// current view is queried again (ratings, trash, tags and folders can move items in or out
    /// of it), the touched folders' counts, notes, tag counts and the sidebar counters are
    /// refreshed. The library has already patched its catalog in place, so the re-query is
    /// answered from it. The desktop Undo stack is cleared: its steps were recorded against
    /// values these writes changed, so a later Ctrl+Z would restore state it never saw. Returns
    /// whether there was anything on it to clear, so the caller can say so in its toast.
    pub(crate) fn refresh_after_change_set(&mut self, ops: &[phoenix_core::ChangeOp]) -> bool {
        use phoenix_core::ChangeOp;
        let ids: Vec<ItemId> = ops
            .iter()
            .map(ChangeOp::item_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for (id, state) in self.edit_states(&ids) {
            self.patch_item(id, |row| {
                row.rating = state.rating;
                row.favourite = state.favourite;
                row.seen = state.seen;
                row.name.clone_from(&state.name);
            });
            // The inspector shows the new values at once (the detail re-read below is async).
            if let Some(d) = self.selected_item_detail.as_mut().filter(|d| d.id == id) {
                d.rating = state.rating;
                d.favourite = state.favourite;
                d.seen = state.seen;
                d.name.clone_from(&state.name);
            }
        }
        if ops
            .iter()
            .any(|op| matches!(op, ChangeOp::SetAnnotation { .. }))
        {
            self.annotations.clear();
        }
        let folders: Vec<FolderId> = ops
            .iter()
            .filter_map(|op| match op {
                ChangeOp::AddToFolder { folder_id, .. }
                | ChangeOp::RemoveFromFolder { folder_id, .. } => Some(*folder_id),
                _ => None,
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if let Some(lib) = self.live_library.clone() {
            for folder in &folders {
                self.set_direct_count(*folder, lib.folder_direct_count(*folder));
            }
        }
        if ops.iter().any(|op| {
            matches!(
                op,
                ChangeOp::AddTag { .. }
                    | ChangeOp::RemoveTag { .. }
                    | ChangeOp::AcceptSuggestedTag { .. }
            )
        }) {
            self.invalidate_tags_browser();
            if self.tags_browser_open {
                self.ensure_tags_browser_loaded();
            }
        }
        let cleared_undo = self.undo.can_undo() || self.undo.can_redo();
        self.undo.clear();
        self.invalidate_multi_meta();
        self.refresh_live_query();
        self.sync_selected_detail();
        self.resync_inspector_editors();
        self.refresh_counts();
        cleared_undo
    }

    /// Everything that shows tags follows a tag rename, merge, delete or restore.
    fn after_tag_structure_change(&mut self) {
        self.reload_tag_catalog_async();
        crate::inspector::invalidate_multi_tags();
        self.annotations.clear();
        self.refresh_live_query();
        self.sync_selected_detail();
        self.refresh_counts();
    }

    /// Mirrors folders that left the library in memory: they leave the sidebar's expanded set
    /// and navigation history, and when the open folder was one of them the view moves to
    /// `parent` (or the library root).
    fn mirror_folders_removed(&mut self, removed: &[FolderId], parent: Option<FolderId>) {
        let removed: HashSet<FolderId> = removed.iter().copied().collect();
        self.sidebar_expanded.retain(|f| !removed.contains(f));
        self.nav_back
            .retain(|s| s.active_folder.is_none_or(|f| !removed.contains(&f)));
        self.nav_forward
            .retain(|s| s.active_folder.is_none_or(|f| !removed.contains(&f)));
        if self
            .folder_context_target
            .is_some_and(|f| removed.contains(&f))
        {
            self.folder_context_target = None;
        }
        let was_open = self.active_folder.is_some_and(|f| removed.contains(&f));
        self.reload_library_metadata();
        if was_open {
            match parent.filter(|p| !removed.contains(p) && self.folder(*p).is_some()) {
                Some(parent) => self.open_folder_generic(parent),
                None => self.open_library_root(),
            }
            // Navigating pushed the location being left (the deleted folder) onto Back.
            self.nav_back
                .retain(|s| s.active_folder.is_none_or(|f| !removed.contains(&f)));
        } else {
            self.refresh_live_query();
        }
    }

    /// The grid's list changes when items enter or leave the open folder.
    fn after_membership_change(&mut self, folders: &[FolderId]) {
        let open = self.active_folder;
        let open_folder_changed = self.active_view == ActiveView::SetDetail
            && open.is_some_and(|open| {
                folders.contains(&open) || self.is_ancestor_of_any(open, folders)
            });
        if open_folder_changed || self.unsorted_only {
            self.refresh_live_query();
        }
        self.sync_selected_detail();
        self.refresh_counts();
    }

    /// Whether `ancestor` lies above any of `folders` (the open folder shows its subfolders).
    fn is_ancestor_of_any(&self, ancestor: FolderId, folders: &[FolderId]) -> bool {
        if !self.include_subfolders {
            return false;
        }
        folders.iter().any(|folder| {
            let mut cursor = self.folder(*folder).and_then(|f| f.parent_id);
            let mut hops = 0;
            while let Some(current) = cursor {
                if current == ancestor {
                    return true;
                }
                cursor = self.folder(current).and_then(|f| f.parent_id);
                hops += 1;
                if hops > 4096 {
                    break;
                }
            }
            false
        })
    }

    /// Adds `delta` to the item count of `folder` and of every ancestor (the sidebar shows
    /// recursive counts), without re-reading the 54 k-folder tree.
    fn adjust_folder_counts(&mut self, folder: FolderId, delta: i64) {
        if delta == 0 {
            return;
        }
        let bump = |n: u32| u32::try_from((i64::from(n) + delta).max(0)).unwrap_or(u32::MAX);
        let mut cursor = Some(folder);
        let mut hops = 0;
        let mut first = true;
        while let Some(current) = cursor {
            let Some(index) = self.folder_slot(current) else {
                break;
            };
            cursor = self.folders[index].parent_id;
            self.folders[index].item_count = bump(self.folders[index].item_count);
            let meta = self.folder_meta.entry(current).or_default();
            meta.recursive_item_count = bump(meta.recursive_item_count);
            if first {
                meta.direct_item_count = bump(meta.direct_item_count);
                meta.has_direct_items = meta.direct_item_count > 0;
                first = false;
            }
            hops += 1;
            if hops > 4096 {
                break;
            }
        }
        self.touch_folder_tree();
    }

    // ── Recorded item edits ──────────────────────────────────────────────────────────────

    /// Sets the rating of `ids` in one transaction and records one Undo step.
    pub fn apply_items_rating(&mut self, ids: &[ItemId], rating: u8) {
        let rating = rating.min(5);
        let old = self.record_old(ids);
        let redo = Edit::Rating(ids.iter().map(|id| (*id, rating)).collect());
        if !self.exec_edit(&redo) {
            return;
        }
        if old.is_none() && !ids.is_empty() {
            self.undo_cannot_follow_unrecorded_edit();
        }
        if let Some(old) = old.filter(|old| old.iter().any(|s| s.rating != rating)) {
            let undo = Edit::Rating(old.iter().map(|s| (s.id, s.rating)).collect());
            self.record_undo("Rating", undo, redo);
        }
    }

    pub fn apply_items_favourite(&mut self, ids: &[ItemId], fav: bool) {
        let old = self.record_old(ids);
        let redo = Edit::Favourite(ids.iter().map(|id| (*id, fav)).collect());
        if !self.exec_edit(&redo) {
            return;
        }
        if old.is_none() && !ids.is_empty() {
            self.undo_cannot_follow_unrecorded_edit();
        }
        if let Some(old) = old.filter(|old| old.iter().any(|s| s.favourite != fav)) {
            let undo = Edit::Favourite(old.iter().map(|s| (s.id, s.favourite)).collect());
            self.record_undo(if fav { "Favorite" } else { "Unfavorite" }, undo, redo);
            self.quick_toast(favourite_toast(fav, ids.len()));
        }
    }

    pub fn apply_items_seen(&mut self, ids: &[ItemId], seen: bool) {
        let old = self.record_old(ids);
        let redo = Edit::Seen(ids.iter().map(|id| (*id, seen)).collect());
        if !self.exec_edit(&redo) {
            return;
        }
        if old.is_none() && !ids.is_empty() {
            self.undo_cannot_follow_unrecorded_edit();
        }
        if let Some(old) = old.filter(|old| old.iter().any(|s| s.seen != seen)) {
            let undo = Edit::Seen(old.iter().map(|s| (s.id, s.seen)).collect());
            self.record_undo(if seen { "Mark seen" } else { "Mark unseen" }, undo, redo);
        }
    }

    /// An edit that could not be recorded (too many items, or a row that vanished) has been
    /// applied: the older steps would now undo against state they never saw, so the stack is
    /// cleared instead of letting a later Ctrl+Z revert history partially.
    fn undo_cannot_follow_unrecorded_edit(&mut self) {
        self.undo.clear();
    }

    /// The previous values of `ids` when the batch is small enough to be undoable.
    fn record_old(&self, ids: &[ItemId]) -> Option<Vec<ItemEditState>> {
        if ids.is_empty() || ids.len() > UNDO_MAX_ITEMS {
            return None;
        }
        let mut states = self.edit_states(ids);
        let old: Vec<ItemEditState> = ids.iter().filter_map(|id| states.remove(id)).collect();
        (old.len() == ids.len()).then_some(old)
    }

    /// Renames one item, recorded.
    pub fn record_rename(&mut self, id: ItemId, new_name: &str) -> bool {
        let redo = Edit::Name(id, new_name.to_owned());
        let check = self.step_check(&redo);
        let Some(old) = self.edit_states(&[id]).remove(&id).map(|s| s.name) else {
            self.status_toast = Some("The item is no longer available.".into());
            return false;
        };
        let undo = Edit::Name(id, old.clone());
        if !self.exec_history_edit(&redo, &undo, &check) {
            return false;
        }
        if old != new_name {
            let mut entry = UndoEntry::new("Rename", undo, redo);
            entry.check = check;
            self.undo.record(entry);
        }
        true
    }

    /// Sets the note of one item, recorded.
    pub fn record_annotation(&mut self, id: ItemId, note: Option<String>) -> bool {
        let old = self.edit_states(&[id]).remove(&id).map(|s| s.annotation);
        let redo = Edit::Annotation(id, note.clone());
        if !self.exec_edit(&redo) {
            return false;
        }
        if old.is_none() {
            self.undo_cannot_follow_unrecorded_edit();
        }
        if let Some(old) = old.filter(|old| *old != note) {
            self.record_undo("Note", Edit::Annotation(id, old), redo);
        }
        true
    }

    /// Sets the source URL of one item, recorded.
    pub fn record_url(&mut self, id: ItemId, url: Option<String>) -> bool {
        let old = self.edit_states(&[id]).remove(&id).map(|s| s.url);
        let redo = Edit::Url(id, url.clone());
        if !self.exec_edit(&redo) {
            return false;
        }
        if old.is_none() {
            self.undo_cannot_follow_unrecorded_edit();
        }
        if let Some(old) = old.filter(|old| *old != url) {
            self.record_undo("Source URL", Edit::Url(id, old), redo);
        }
        true
    }

    /// The tag id for `name` (compared without case) from the catalog.
    pub fn tag_id_by_name(&self, name: &str) -> Option<TagId> {
        self.tag_catalog
            .iter()
            .filter(|(_, info)| info.name.eq_ignore_ascii_case(name.trim()))
            .map(|(id, _)| *id)
            .min_by_key(|id| id.0)
    }

    /// Adds the tag called `name` to `ids` in one transaction (creating it when missing) and
    /// records one Undo step that removes it again from the items that did not have it.
    pub fn apply_items_add_tag(&mut self, ids: &[ItemId], name: &str) -> Option<TagId> {
        if self.reject_if_item_edit_blocked("tag items") {
            return None;
        }
        let name = name.trim();
        if name.is_empty() || ids.is_empty() {
            return None;
        }
        let known = self.tag_id_by_name(name);
        let had: HashSet<ItemId> = match (&self.live_library, known) {
            (Some(lib), Some(tag)) => lib.items_with_tag(ids, tag),
            _ => HashSet::new(),
        };
        let stamp = now_ms();
        let tag = if let Some(lib) = self.live_library.clone() {
            match lib.batch_add_tag(ids, name, stamp) {
                Ok(tag) => tag,
                Err(e) => {
                    self.status_toast = Some(format!("Could not save: {e}"));
                    return None;
                }
            }
        } else {
            known.unwrap_or_else(|| {
                TagId(self.tag_catalog.keys().map(|t| t.0).max().unwrap_or(100) + 1)
            })
        };
        self.tag_catalog
            .entry(tag)
            .or_insert_with(|| TagDisplayInfo {
                name: name.to_string(),
                group: "General".to_string(),
            });
        let added: Vec<ItemId> = ids.iter().copied().filter(|id| !had.contains(id)).collect();
        if !added.is_empty() {
            self.record_undo(
                format!("Add tag “{name}”"),
                Edit::RemoveTag {
                    ids: added.clone(),
                    tag,
                },
                Edit::AddTag { ids: added, tag },
            );
        }
        if known.is_none() {
            self.touch_tag_tree();
        }
        self.sync_selected_detail_tags(ids, tag);
        crate::inspector::invalidate_multi_tags();
        self.note_recent_tag(tag);
        self.refresh_tag_recursive_counts();
        Some(tag)
    }

    /// Shows a short toast that has nothing to do with a filter: any filter link the previous
    /// toast carried is dropped with it (so this toast dismisses itself and dismissing it never
    /// removes a filter).
    pub fn quick_toast(&mut self, message: impl Into<String>) {
        self.status_toast_filter = None;
        self.status_toast = Some(message.into());
    }

    /// Which of `ids` carry the confirmed tag `tag`: from the catalog bitmaps when it is warm
    /// (no SQL, any size), else SQLite.
    fn holders_of_tag(&self, ids: &[ItemId], tag: TagId) -> HashSet<ItemId> {
        let Some(lib) = &self.live_library else {
            // Headless: only the open item's detail is known.
            return self
                .selected_item_detail
                .as_ref()
                .filter(|d| ids.contains(&d.id))
                .filter(|d| d.tags.iter().any(|t| t.tag_id == tag && !t.suggested))
                .map(|d| d.id)
                .into_iter()
                .collect();
        };
        lib.with_fresh_catalog(|cat| {
            let bitmap = cat.by_tag.get(&tag);
            ids.iter()
                .copied()
                .filter(|id| {
                    bitmap.is_some_and(|b| cat.slot_of(id.0).is_some_and(|slot| b.contains(slot)))
                })
                .collect::<HashSet<ItemId>>()
        })
        .unwrap_or_else(|| lib.items_with_tag(ids, tag))
    }

    /// Whether every one of `ids` carries the confirmed tag `tag`.
    pub fn all_have_tag(&self, ids: &[ItemId], tag: TagId) -> bool {
        !ids.is_empty() && self.holders_of_tag(ids, tag).len() == ids.len()
    }

    /// The quick-tag lists of the open library (by tag name: tag ids belong to one library).
    fn quick_tags(&self) -> Option<&crate::state::QuickTags> {
        self.prefs.quick_tags.get(&self.quick_tags_key())
    }

    pub(crate) fn quick_tags_key(&self) -> String {
        self.active_library_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Whether `tag` is pinned to the Tag menu of the open library.
    pub fn is_pinned_tag(&self, tag: TagId) -> bool {
        let Some(name) = self.tag_catalog.get(&tag).map(|t| t.name.as_str()) else {
            return false;
        };
        self.quick_tags()
            .is_some_and(|q| q.pinned.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    /// The tags the right-click Tag menu offers as one-click toggles: the library's pinned ones,
    /// then its most recently used (at most [`crate::state::QUICK_TAG_ENTRIES`] in all), each
    /// with whether all of `ids` already carry it. Tags deleted since are skipped. The check
    /// marks come from the warm catalog only and only for selections of up to
    /// [`crate::state::QUICK_TAG_CHECK_ITEMS`] items: opening the menu never scans a huge
    /// selection and never runs SQL (above that, or while the catalog is cold, no mark shows;
    /// the click itself still decides correctly).
    pub fn quick_tag_entries(&self, ids: &[ItemId]) -> Vec<(TagId, String, bool)> {
        let Some(quick) = self.quick_tags() else {
            return Vec::new();
        };
        let checkable = !ids.is_empty()
            && ids.len() <= crate::state::QUICK_TAG_CHECK_ITEMS
            && self
                .live_library
                .as_ref()
                .is_some_and(|lib| lib.is_catalog_ready());
        let mut seen = HashSet::new();
        quick
            .pinned
            .iter()
            .chain(quick.recent.iter())
            .filter_map(|name| {
                let tag = self.tag_id_by_name(name)?;
                seen.insert(tag).then_some(tag)
            })
            .take(crate::state::QUICK_TAG_ENTRIES)
            .map(|tag| {
                let name = self
                    .tag_catalog
                    .get(&tag)
                    .map(|t| t.name.clone())
                    .unwrap_or_default();
                let all = checkable && self.all_have_tag(ids, tag);
                (tag, name, all)
            })
            .collect()
    }

    /// Remembers `tag` as the open library's most recently used one.
    pub fn note_recent_tag(&mut self, tag: TagId) {
        let Some(name) = self.tag_catalog.get(&tag).map(|t| t.name.clone()) else {
            return;
        };
        let key = self.quick_tags_key();
        let quick = self.prefs.quick_tags.entry(key).or_default();
        if quick
            .recent
            .first()
            .is_some_and(|n| n.eq_ignore_ascii_case(&name))
        {
            return;
        }
        quick.recent.retain(|n| !n.eq_ignore_ascii_case(&name));
        quick.recent.insert(0, name);
        quick.recent.truncate(crate::state::RECENT_TAGS);
        self.save_prefs();
    }

    /// Pins or unpins `tag` in the open library's Tag menu.
    pub fn toggle_pinned_tag(&mut self, tag: TagId) {
        let Some(name) = self.tag_catalog.get(&tag).map(|t| t.name.clone()) else {
            return;
        };
        let pinned = self.is_pinned_tag(tag);
        let key = self.quick_tags_key();
        let quick = self.prefs.quick_tags.entry(key).or_default();
        if pinned {
            quick.pinned.retain(|n| !n.eq_ignore_ascii_case(&name));
        } else {
            quick.pinned.push(name.clone());
        }
        self.save_prefs();
        self.quick_toast(if pinned {
            format!("Unpinned “{name}” from Quick Tags")
        } else {
            format!("Pinned “{name}” to Quick Tags")
        });
    }

    /// Adds `tag` (by id, so same-named tags stay apart) to the items of `ids` that lack it in
    /// one recorded step. `None` when the edit was refused or failed, `Some(0)` when every item
    /// already had it, else how many items it was added to.
    pub fn apply_items_add_tag_id(&mut self, ids: &[ItemId], tag: TagId) -> Option<usize> {
        if self.reject_if_item_edit_blocked("tag items") {
            return None;
        }
        let name = self.tag_catalog.get(&tag).map(|t| t.name.clone())?;
        let had = self.holders_of_tag(ids, tag);
        let added: Vec<ItemId> = ids.iter().copied().filter(|id| !had.contains(id)).collect();
        if added.is_empty() {
            return Some(0);
        }
        let edit = Edit::AddTag {
            ids: added.clone(),
            tag,
        };
        if !self.exec_edit(&edit) {
            return None;
        }
        let count = added.len();
        self.record_undo(
            format!("Add tag “{name}”"),
            Edit::RemoveTag { ids: added, tag },
            edit,
        );
        self.sync_selected_detail_tags(ids, tag);
        crate::inspector::invalidate_multi_tags();
        self.note_recent_tag(tag);
        self.quick_toast(if count == 1 {
            format!("Added tag “{name}”")
        } else {
            format!("Added tag “{name}” to {}", plural(count, "item", "items"))
        });
        Some(count)
    }

    /// One click in the Tag menu: removes `tag` from every item of `ids` when all of them carry
    /// it, otherwise adds it to the ones that lack it. One undoable step, one quick toast. Works
    /// for any selection size and a cold catalog too: when the add finds nothing to add (every
    /// item had it), the click removes it.
    pub fn quick_toggle_tag(&mut self, ids: &[ItemId], tag: TagId) {
        if ids.is_empty() {
            return;
        }
        if self.apply_items_add_tag_id(ids, tag) == Some(0) && self.apply_items_remove_tag(ids, tag)
        {
            crate::inspector::invalidate_multi_tags();
            self.note_recent_tag(tag);
        }
    }

    /// Patches the inspector detail in place so the new tag chip shows at once (the database
    /// already has it; a later detail refresh only confirms).
    fn sync_selected_detail_tags(&mut self, ids: &[ItemId], tag: TagId) {
        let Some(item) = self
            .selected_item_detail
            .as_mut()
            .filter(|i| ids.contains(&i.id))
        else {
            return;
        };
        if let Some(existing) = item.tags.iter_mut().find(|t| t.tag_id == tag) {
            // A suggested tag the user adds by hand becomes confirmed.
            existing.suggested = false;
        } else {
            item.tags.push(TagAssignment {
                tag_id: tag,
                suggested: false,
                provenance: phoenix_core::Provenance {
                    source: "user".to_string(),
                    updated_at_ms: now_ms(),
                    confidence_bps: None,
                },
            });
        }
        if self.tag_popup.target.is_some() {
            self.refresh_tag_popup_cache();
        }
    }

    /// Removes `tag` from one item, recorded.
    pub fn record_remove_tag(&mut self, id: ItemId, tag: TagId) -> bool {
        let edit = Edit::RemoveTag { ids: vec![id], tag };
        if !self.exec_edit(&edit) {
            return false;
        }
        let name = self
            .tag_catalog
            .get(&tag)
            .map_or_else(|| format!("#{}", tag.0), |t| t.name.clone());
        self.record_undo(
            format!("Remove tag “{name}”"),
            Edit::AddTag { ids: vec![id], tag },
            edit,
        );
        true
    }

    /// Moves `ids` to the Suzaku Trash in one transaction (one Undo step, one snapshot rebuild).
    /// Caps Undo payload at [`UNDO_MAX_ITEMS`] so Ctrl+A + Delete on 1M+ items never retains
    /// duplicate multi-megabyte ID vectors in RAM.
    pub fn apply_items_trash(&mut self, ids: &[ItemId]) -> bool {
        if ids.is_empty() {
            return false;
        }
        if self.reject_if_item_edit_blocked("move items to the Trash")
            || self.reject_if_any_item_locked(ids, "move items to the Trash")
        {
            return false;
        }
        let redo = Edit::Trash(ids.to_vec());
        if !self.exec_edit(&redo) {
            return false;
        }
        if ids.len() <= UNDO_MAX_ITEMS {
            self.record_undo("Move to Trash", Edit::Restore(ids.to_vec()), redo);
        } else {
            self.undo.clear();
        }
        self.quick_toast(if ids.len() == 1 {
            "Moved to Trash".to_string()
        } else {
            format!("Moved {} items to Trash", ids.len())
        });
        true
    }

    /// Restores `ids` from the Trash.
    pub fn apply_items_restore(&mut self, ids: &[ItemId]) -> bool {
        if ids.is_empty() {
            return false;
        }
        let redo = Edit::Restore(ids.to_vec());
        if !self.exec_edit(&redo) {
            return false;
        }
        self.record_undo("Restore from Trash", Edit::Trash(ids.to_vec()), redo);
        self.quick_toast(if ids.len() == 1 {
            "Restored from Trash".to_string()
        } else {
            format!("Restored {} items from Trash", ids.len())
        });
        true
    }

    // ── Trash view ───────────────────────────────────────────────────────────────────────

    /// Restores the selected trashed items.
    pub fn restore_selected_from_trash(&mut self) {
        if self.reject_if_item_edit_blocked("restore items from Trash") {
            return;
        }
        let ids = self.selection_ids();
        if ids.is_empty() {
            self.status_toast = Some("Select trashed items to restore".to_string());
            return;
        }
        if self.apply_items_restore(&ids) {
            self.status_toast = Some(format!("Restored {}", plural(ids.len(), "item", "items")));
        }
    }

    /// Restores every trashed item.
    pub fn restore_all_from_trash(&mut self) {
        if self.reject_if_item_edit_blocked("restore items from Trash") {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        match lib.restore_all_from_trash() {
            Ok(ids) => {
                let count = ids.len();
                if count <= UNDO_MAX_ITEMS && count > 0 {
                    self.record_undo(
                        "Restore all from Trash",
                        Edit::Trash(ids.clone()),
                        Edit::Restore(ids),
                    );
                } else {
                    self.undo.clear();
                }
                self.refresh_live_query();
                self.refresh_counts();
                self.status_toast = Some(format!("Restored {}", plural(count, "item", "items")));
            }
            Err(e) => self.status_toast = Some(format!("Could not restore: {e}")),
        }
    }

    /// Reads what Empty Trash would delete and leave, off the UI thread (inline without a
    /// waker), for the confirmation dialog.
    pub fn refresh_trash_plan(&mut self) {
        self.trash_plan = None;
        self.trash_plan_error = None;
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let Some(waker) = self.waker.clone() else {
            self.apply_trash_plan(lib.trash_plan().map_err(|e| e.to_string()));
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        // If the thread cannot start the dialog keeps its generic wording (no plan).
        let _ = std::thread::Builder::new()
            .name("suzaku-trash-plan".into())
            .spawn(move || {
                let plan = lib.trash_plan().map_err(|e| e.to_string());
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::TrashPlan(plan));
                waker();
            });
    }

    /// Stores the counted plan, or the reason it could not be counted (the dialog then shows
    /// the error and cannot be confirmed: it must never say "delete 0 items" for a count that
    /// failed).
    pub(crate) fn apply_trash_plan(
        &mut self,
        plan: Result<crate::library::EmptyTrashPlan, String>,
    ) {
        match plan {
            Ok(plan) => {
                self.trash_plan = Some(plan);
                self.trash_plan_error = None;
            }
            Err(e) => {
                self.trash_plan = None;
                self.trash_plan_error = Some(e);
            }
        }
    }

    /// Permanently deletes the Trash (what `PURGEABLE_TRASH_SQL` allows): database rows and
    /// Suzaku's own `uploads/` copies. Never touches a file of the Eagle library. Cannot be
    /// undone. Runs on a worker thread in the interactive window (the delete can take long and
    /// must wait for the write lock behind a concurrent sync commit), inline otherwise.
    pub fn empty_trash_now(&mut self) {
        if self.reject_if_item_edit_blocked("empty the Trash") {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        if self.trash_emptying {
            self.status_toast = Some("The Trash is already being emptied".to_string());
            return;
        }
        // The dialog's counted ids: exactly those are deleted. No plan (a direct call): the
        // whole purgeable trash.
        let plan_ids = self.trash_plan.take().map(|p| p.purge_ids);
        let Some(waker) = self.waker.clone() else {
            let result = match &plan_ids {
                Some(ids) => lib.empty_trash_of(ids),
                None => lib.empty_trash(),
            }
            .map_err(|e| e.to_string());
            self.finish_empty_trash(result);
            return;
        };
        self.trash_emptying = true;
        self.status_toast = Some("Emptying the Trash…".to_string());
        let inbox = Arc::clone(&self.aux_inbox);
        let guard_inbox = Arc::clone(&self.aux_inbox);
        let guard_waker = waker.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-empty-trash".into())
            .spawn(move || {
                let result = match &plan_ids {
                    Some(ids) => lib.empty_trash_of(ids),
                    None => lib.empty_trash(),
                }
                .map_err(|e| e.to_string());
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::TrashEmptied(result));
                waker();
            });
        if spawned.is_err() {
            guard_inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::TrashEmptied(Err(
                    "could not start the worker".to_string()
                )));
            guard_waker();
        }
    }

    /// The UI half of Empty Trash: refreshes the grid and counters and reports the outcome.
    pub(crate) fn finish_empty_trash(
        &mut self,
        result: Result<crate::library::EmptyTrashReport, String>,
    ) {
        self.trash_emptying = false;
        self.trash_plan = None;
        self.trash_plan_error = None;
        match result {
            Ok(report) => {
                self.undo.clear();
                self.multi_selection.clear();
                self.selected_item = None;
                self.selected_item_detail = None;
                self.sync_batch_edits_selection();
                self.invalidate_multi_meta();
                self.refresh_live_query();
                self.reload_library_metadata();
                self.status_toast = Some(format!(
                    "Emptied the Trash: {} deleted{}",
                    plural(report.rows_deleted, "item", "items"),
                    match (report.files_skipped, report.kept_synced) {
                        (0, 0) => String::new(),
                        (skipped, 0) => format!(" ({skipped} files left in place)"),
                        (0, kept) => format!(
                            " ({} kept: still in the source app's trash)",
                            plural(kept, "item", "items")
                        ),
                        (skipped, kept) => format!(
                            " ({skipped} files left in place; {} kept: still in the source app's trash)",
                            plural(kept, "item", "items")
                        ),
                    }
                ));
            }
            Err(e) => self.status_toast = Some(format!("Could not empty the Trash: {e}")),
        }
    }

    // ── Folders ──────────────────────────────────────────────────────────────────────────

    /// Renames a folder (recorded).
    pub fn rename_folder_recorded(&mut self, id: FolderId, new_name: &str) -> bool {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            self.status_toast = Some("A folder needs a name".to_string());
            return false;
        }
        let Some(old) = self.folder(id).map(|f| f.name.clone()) else {
            return false;
        };
        if old == new_name {
            return true;
        }
        let redo = Edit::RenameFolder(id, new_name.to_string());
        if !self.exec_edit(&redo) {
            return false;
        }
        self.record_undo("Rename folder", Edit::RenameFolder(id, old), redo);
        self.status_toast = Some(format!("Renamed folder to “{new_name}”"));
        true
    }

    // ── Smart Folders ────────────────────────────────────────────────────────────────────

    /// Stores the in-memory Smart Folder list, or puts `before` back when the write failed (or
    /// Read-Only Mode refused it; the toast says why), so the sidebar never shows a change that
    /// was not saved.
    pub(crate) fn commit_smart_folders(
        &mut self,
        before: Vec<crate::state::SmartFolderPreset>,
    ) -> bool {
        if self.save_smart_folders_to_library() {
            return true;
        }
        self.smart_folders = before;
        false
    }

    /// Deletes the Smart Folder `preset_id` (recorded: the toast offers Undo). Only the saved
    /// filter goes; no item changes. `false` when nothing was deleted (a failed write rolls
    /// back and toasts the error instead). Unknown ids are a no-op.
    pub fn delete_smart_folder_recorded(&mut self, preset_id: &str) -> bool {
        if self.reject_if_read_only("delete a Smart Folder") {
            return false;
        }
        let Some(index) = self.smart_folders.iter().position(|p| p.id == preset_id) else {
            return false;
        };
        let preset = self.smart_folders[index].clone();
        let redo = Edit::DeleteSmartFolder(preset.id.clone());
        if !self.exec_edit(&redo) {
            return false;
        }
        let name = preset.name.clone();
        self.record_undo(
            format!("Delete Smart Folder “{name}”"),
            Edit::RestoreSmartFolder {
                index,
                preset: SmartFolderSnapshot::new(preset),
            },
            redo,
        );
        self.status_toast = Some(format!("Deleted Smart Folder “{name}”"));
        true
    }

    /// Replaces the filter of Smart Folder `preset_id` with the current filter set (the fields
    /// [`DesktopState::save_current_filter_as_smart_folder`] captures), keeping its id and
    /// name. Recorded, so the toast offers Undo. `false` when nothing changed: an unknown id, a
    /// filter that already matches, or a failed write (rolled back, with an error toast).
    pub fn update_smart_folder_from_filter(&mut self, preset_id: &str) -> bool {
        if self.reject_if_read_only("update a Smart Folder") {
            return false;
        }
        let Some(old) = self
            .smart_folders
            .iter()
            .find(|p| p.id == preset_id)
            .cloned()
        else {
            return false;
        };
        let name = old.name.clone();
        let new = self.smart_folder_preset_from_current_filter(old.id.clone(), name.clone());
        let (old, new) = (SmartFolderSnapshot::new(old), SmartFolderSnapshot::new(new));
        if old == new {
            self.status_toast = Some(format!(
                "Smart Folder “{name}” already matches the current filter"
            ));
            return false;
        }
        let redo = Edit::SmartFolderFilter(new);
        if !self.exec_edit(&redo) {
            return false;
        }
        self.record_undo(
            format!("Update Smart Folder “{name}”"),
            Edit::SmartFolderFilter(old),
            redo,
        );
        self.status_toast = Some(format!(
            "Updated Smart Folder “{name}” from the current filter"
        ));
        true
    }

    /// Deletes a folder (never its items) and mirrors the change in memory (recorded).
    pub fn delete_folder_now(&mut self, id: FolderId, mode: FolderDeleteMode) -> bool {
        if self.reject_if_item_edit_blocked("delete a folder") {
            return false;
        }
        let Some(name) = self.folder(id).map(|f| f.name.clone()) else {
            return false;
        };
        let parent = self.folder(id).and_then(|f| f.parent_id);
        let Some(lib) = self.live_library.clone() else {
            // Demo: drop it from the in-memory tree.
            self.tree_generation = self.tree_generation.wrapping_add(1);
            self.folders.retain(|f| f.id != id);
            self.touch_folder_tree();
            return true;
        };
        let report = match lib.delete_folder(id, mode) {
            Ok(report) => report,
            Err(e) => {
                self.status_toast = Some(format!("Could not delete folder: {e}"));
                return false;
            }
        };
        match report.snapshots.clone() {
            Some(folders) => self.record_undo(
                "Delete folder",
                Edit::RestoreFolders {
                    folders,
                    children: report.moved_children.clone(),
                },
                Edit::DeleteFolder { id, mode },
            ),
            // Too many filed items to keep: older steps cannot follow it.
            None => self.undo_cannot_follow_unrecorded_edit(),
        }
        self.mirror_folders_removed(&report.removed, parent);
        self.status_toast = Some(format!(
            "Deleted folder “{name}” (its {} stayed in the library)",
            plural(report.detached_edges, "item", "items")
        ));
        true
    }

    /// Moves a folder under `new_parent` (`None` = top level).
    pub fn move_folder_now(&mut self, id: FolderId, new_parent: Option<FolderId>) -> bool {
        if self.reject_if_read_only("move a folder") {
            return false;
        }
        let Some(name) = self.folder(id).map(|f| f.name.clone()) else {
            return false;
        };
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        let before = self
            .folder(id)
            .map(|f| (f.parent_id, i64::from(f.sort_order)));
        let new_order = match lib.move_folder(id, new_parent) {
            Ok(order) => i64::from(order),
            Err(e) => {
                self.status_toast = Some(format!("Could not move folder: {e}"));
                return false;
            }
        };
        if let Some((old_parent, old_order)) = before {
            self.record_undo(
                "Move folder",
                Edit::MoveFolder {
                    id,
                    parent: old_parent,
                    sort_order: Some(old_order),
                },
                Edit::MoveFolder {
                    id,
                    parent: new_parent,
                    sort_order: Some(new_order),
                },
            );
        }
        self.reload_library_metadata();
        if let Some(parent) = new_parent {
            self.sidebar_expanded.insert(parent);
            self.touch_folder_tree();
        }
        self.status_toast = Some(
            match new_parent.and_then(|p| self.folder(p).map(|f| f.name.clone())) {
                Some(parent) => format!("Moved “{name}” into “{parent}”"),
                None => format!("Moved “{name}” to the top level"),
            },
        );
        true
    }

    /// Files `ids` into `target`, or moves them there out of `move_from`. One transaction, one
    /// Undo step that restores the exact previous membership.
    pub fn assign_items_to_folder(
        &mut self,
        ids: &[ItemId],
        target: FolderId,
        move_from: Option<FolderId>,
    ) -> bool {
        if self.reject_if_item_edit_blocked("move items between folders") {
            return false;
        }
        if ids.is_empty() {
            self.status_toast = Some("Select items first".to_string());
            return false;
        }
        let Some(target_name) = self.folder(target).map(|f| f.name.clone()) else {
            return false;
        };
        let (to_add, to_remove): (Vec<ItemId>, Vec<ItemId>) = match &self.live_library {
            Some(lib) => {
                let in_target = lib.items_in_folder(ids, target);
                let in_source: HashSet<ItemId> = move_from
                    .filter(|from| *from != target)
                    .map(|from| lib.items_in_folder(ids, from))
                    .unwrap_or_default();
                (
                    ids.iter()
                        .copied()
                        .filter(|id| !in_target.contains(id))
                        .collect(),
                    ids.iter()
                        .copied()
                        .filter(|id| in_source.contains(id))
                        .collect(),
                )
            }
            None => (ids.to_vec(), Vec::new()),
        };
        let source = move_from.filter(|from| *from != target);
        if to_add.is_empty() && to_remove.is_empty() {
            self.status_toast = Some(format!("Already in “{target_name}”"));
            return true;
        }
        let ok = match &self.live_library {
            Some(lib) => lib
                .move_items_to_folder(ids, source, target)
                .map_err(|e| e.to_string()),
            None => Ok(()),
        };
        if let Err(e) = ok {
            self.status_toast = Some(format!("Could not save: {e}"));
            return false;
        }
        self.adjust_folder_counts(target, to_add.len() as i64);
        if let Some(source) = source {
            self.adjust_folder_counts(source, -(to_remove.len() as i64));
        }
        let mut redo = vec![Edit::AddToFolder {
            ids: to_add.clone(),
            folder: target,
        }];
        let mut undo = vec![Edit::RemoveFromFolder {
            ids: to_add.clone(),
            folder: target,
        }];
        if let Some(source) = source
            && !to_remove.is_empty()
        {
            redo.push(Edit::RemoveFromFolder {
                ids: to_remove.clone(),
                folder: source,
            });
            undo.push(Edit::AddToFolder {
                ids: to_remove.clone(),
                folder: source,
            });
        }
        self.record_undo(
            if source.is_some() {
                "Move to folder"
            } else {
                "Add to folder"
            },
            Edit::Many(undo),
            Edit::Many(redo),
        );
        let affected: Vec<FolderId> = source.into_iter().chain([target]).collect();
        self.after_membership_change(&affected);
        let verb = if source.is_some() { "Moved" } else { "Added" };
        self.status_toast = Some(format!(
            "{verb} {} to “{target_name}”",
            plural(ids.len(), "item", "items")
        ));
        true
    }

    /// Reorders `moved_ids` inside `folder_id` immediately before `before_id`.
    pub fn reorder_folder_items_now(
        &mut self,
        folder_id: FolderId,
        moved_ids: &[ItemId],
        before_id: ItemId,
    ) -> bool {
        self.reorder_folder_items_at(
            folder_id,
            moved_ids,
            before_id,
            crate::library::FolderDropSide::Before,
        )
    }

    /// Reorders `moved_ids` inside `folder_id` before or after `target_id` in manual folder order.
    /// Runs SQLite persistence off the UI thread when a live UI `waker` is attached.
    pub fn reorder_folder_items_at(
        &mut self,
        folder_id: FolderId,
        moved_ids: &[ItemId],
        target_id: ItemId,
        visual_side: crate::library::FolderDropSide,
    ) -> bool {
        use crate::library::FolderDropSide;
        if self.reject_if_item_edit_blocked("reorder items in a folder") {
            return false;
        }
        if moved_ids.is_empty() || moved_ids.contains(&target_id) {
            return false;
        }
        let logical_side = if self.sort_dir == phoenix_core::SortDir::Desc {
            match visual_side {
                FolderDropSide::Before => FolderDropSide::After,
                FolderDropSide::After => FolderDropSide::Before,
            }
        } else {
            visual_side
        };
        let moved_count = moved_ids.len();
        if let (Some(lib), Some(waker)) = (self.live_library.clone(), self.waker.clone()) {
            let moved_owned = moved_ids.to_vec();
            let inbox = Arc::clone(&self.aux_inbox);
            self.reorder_worker.submit(move || {
                let result = lib
                    .reorder_folder_items_at(folder_id, &moved_owned, target_id, logical_side)
                    .map_err(|e| e.to_string());
                inbox.lock().unwrap_or_else(|e| e.into_inner()).push(
                    crate::state::AuxDelivery::FolderReordered {
                        folder: folder_id,
                        moved_count,
                        result,
                    },
                );
                waker();
            });
            return true;
        }
        match &self.live_library {
            Some(lib) => {
                match lib.reorder_folder_items_at(folder_id, moved_ids, target_id, logical_side) {
                    Ok(Some(diff)) => {
                        self.finish_folder_reordered(folder_id, moved_count, diff);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        self.status_toast = Some(format!("Could not reorder folder: {err}"));
                        false
                    }
                }
            }
            None => {
                self.status_toast = Some(format!(
                    "Reordered {} in folder",
                    plural(moved_count, "item", "items")
                ));
                true
            }
        }
    }

    pub(crate) fn finish_folder_reordered(
        &mut self,
        folder: FolderId,
        moved_count: usize,
        diff: crate::library::FolderReorderDiff,
    ) {
        self.record_undo(
            "Reorder folder items",
            Edit::FolderPositions {
                folder,
                positions: diff.before,
            },
            Edit::FolderPositions {
                folder,
                positions: diff.after,
            },
        );
        self.refresh_live_query();
        self.touch_folder_tree();
        self.status_toast = Some(format!(
            "Reordered {} in folder",
            plural(moved_count, "item", "items")
        ));
    }

    // ── Tags ─────────────────────────────────────────────────────────────────────────────

    /// Opens the Create Tag dialog (at root level or as a child of `parent`), blocked in
    /// Read-Only Mode.
    pub fn open_create_tag(&mut self, parent: Option<TagId>) {
        if self.reject_if_read_only("create a tag") {
            return;
        }
        if let Some(pid) = parent
            && !self.tag_catalog.contains_key(&pid)
        {
            return;
        }
        self.open_dialog(Dialog::CreateTag(parent));
    }

    /// Opens the Move Under Tag (reparent) picker dialog for `id`, blocked in Read-Only Mode.
    pub fn open_reparent_tag(&mut self, id: TagId) {
        if self.reject_if_read_only("move a tag") {
            return;
        }
        if !self.tag_catalog.contains_key(&id) {
            return;
        }
        self.open_dialog(Dialog::ReparentTag(id));
    }

    /// Creates a new tag (at root level or under `parent`) and refreshes the sidebar tag tree.
    pub fn create_tag_now(&mut self, name: &str, parent: Option<TagId>) -> bool {
        if self.reject_if_item_edit_blocked("create a tag") {
            return false;
        }
        let trimmed = name.trim();
        if trimmed.is_empty() {
            self.status_toast = Some("A tag needs a name".to_string());
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        match lib.create_tag(trimmed, None, parent) {
            Ok(tag) => {
                if let Some(pid) = tag.parent_id {
                    self.sidebar_tags_expanded.insert(pid);
                }
                self.tag_catalog.insert(
                    tag.id,
                    crate::state::TagDisplayInfo {
                        name: tag.name.clone(),
                        group: "General".to_string(),
                    },
                );
                if let Some(pid) = tag.parent_id {
                    self.tag_parents.insert(tag.id, pid);
                }
                self.touch_tag_tree();
                self.reload_tag_catalog_async();
                self.status_toast =
                    Some(match tag.parent_id.and_then(|p| self.tag_catalog.get(&p)) {
                        Some(parent_info) => {
                            format!("Created tag “{}” under “{}”", tag.name, parent_info.name)
                        }
                        None => format!("Created tag “{}”", tag.name),
                    });
                true
            }
            Err(e) => {
                self.status_toast = Some(
                    e.to_string()
                        .replace("storage error: ", "")
                        .replace("invalid input: ", ""),
                );
                false
            }
        }
    }

    /// Moves tag `id` under `new_parent` (`None` = root level) with cycle protection and Undo.
    pub fn reparent_tag_now(&mut self, id: TagId, new_parent: Option<TagId>) -> bool {
        if self.reject_if_item_edit_blocked("move a tag") {
            return false;
        }
        if new_parent == Some(id) {
            self.status_toast =
                Some("A tag cannot be moved under itself or its child tags".to_string());
            return false;
        }
        let current_parent = self.tag_parents.get(&id).copied();
        if current_parent == new_parent {
            return true;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        let name = self
            .tag_catalog
            .get(&id)
            .map(|t| t.name.clone())
            .unwrap_or_default();
        match lib.reparent_tag(id, new_parent) {
            Ok(old_parent) => {
                self.record_undo(
                    "Move tag",
                    Edit::ReparentTag {
                        id,
                        parent: old_parent,
                    },
                    Edit::ReparentTag {
                        id,
                        parent: new_parent,
                    },
                );
                if let Some(pid) = new_parent {
                    self.sidebar_tags_expanded.insert(pid);
                    self.tag_parents.insert(id, pid);
                } else {
                    self.tag_parents.remove(&id);
                }
                self.touch_tag_tree();
                self.reload_tag_catalog_async();
                self.refresh_live_query();
                self.status_toast = Some(match new_parent.and_then(|p| self.tag_catalog.get(&p)) {
                    Some(parent_info) => format!("Moved “{name}” under “{}”", parent_info.name),
                    None => format!("Moved “{name}” to root level"),
                });
                true
            }
            Err(e) => {
                self.status_toast = Some(
                    e.to_string()
                        .replace("storage error: ", "")
                        .replace("invalid input: ", ""),
                );
                false
            }
        }
    }

    /// Renames a tag everywhere. A name another tag uses is refused with a clear message.
    pub fn rename_tag_now(&mut self, id: TagId, new_name: &str) -> bool {
        if self.reject_if_item_edit_blocked("rename a tag") {
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        let old_name = self.tag_catalog.get(&id).map(|t| t.name.clone());
        match lib.rename_tag(id, new_name) {
            Ok(_) => {
                if let Some(old_name) = old_name {
                    self.record_undo(
                        "Rename tag",
                        Edit::RenameTag(id, old_name),
                        Edit::RenameTag(id, new_name.trim().to_string()),
                    );
                }
                if let Some(entry) = self.tag_catalog.get_mut(&id) {
                    entry.name = new_name.trim().to_string();
                }
                self.touch_tag_tree();
                self.reload_tag_catalog_async();
                crate::inspector::invalidate_multi_tags();
                self.sync_selected_detail();
                self.status_toast = Some(format!("Renamed tag to “{}”", new_name.trim()));
                true
            }
            Err(e) => {
                self.status_toast = Some(
                    e.to_string()
                        .replace("storage error: ", "")
                        .replace("invalid input: ", ""),
                );
                false
            }
        }
    }

    /// Merges tag `from` into `into` (deduplicated), dropping `from` from every filter.
    pub fn merge_tag_now(&mut self, from: TagId, into: TagId) -> bool {
        if self.reject_if_item_edit_blocked("merge tags") {
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        let names = (
            self.tag_catalog.get(&from).map(|t| t.name.clone()),
            self.tag_catalog.get(&into).map(|t| t.name.clone()),
        );
        match lib.merge_tags(from, into) {
            Ok(report) => {
                match report.undo.clone() {
                    Some(unmerge) => self.record_undo(
                        "Merge tags",
                        Edit::UnmergeTag { unmerge, into },
                        Edit::MergeTag { from, into },
                    ),
                    // Too many items to keep: older steps cannot follow it.
                    None => self.undo_cannot_follow_unrecorded_edit(),
                }
                self.drop_tag_from_filter(from);
                self.reload_tag_catalog_async();
                crate::inspector::invalidate_multi_tags();
                self.refresh_live_query();
                self.sync_selected_detail();
                self.refresh_counts();
                self.status_toast = Some(format!(
                    "Merged “{}” into “{}” ({})",
                    names.0.unwrap_or_default(),
                    names.1.unwrap_or_default(),
                    plural(report.items, "item", "items")
                ));
                true
            }
            Err(e) => {
                self.status_toast = Some(format!("Could not merge: {e}"));
                false
            }
        }
    }

    /// Deletes a tag and its assignments (the items stay).
    pub fn delete_tag_now(&mut self, id: TagId) -> bool {
        if self.reject_if_item_edit_blocked("delete a tag") {
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        let name = self
            .tag_catalog
            .get(&id)
            .map(|t| t.name.clone())
            .unwrap_or_default();
        match lib.delete_tag_for_undo(id) {
            Ok((items, snapshot)) => {
                match snapshot {
                    Some(snapshot) => self.record_undo(
                        "Delete tag",
                        Edit::RestoreTag(snapshot),
                        Edit::DeleteTag(id),
                    ),
                    // Too many items to keep: older steps cannot follow it.
                    None => self.undo_cannot_follow_unrecorded_edit(),
                }
                self.drop_tag_from_filter(id);
                self.reload_tag_catalog_async();
                crate::inspector::invalidate_multi_tags();
                self.refresh_live_query();
                self.sync_selected_detail();
                self.refresh_counts();
                self.status_toast = Some(format!(
                    "Deleted tag “{name}” (removed from {})",
                    plural(items, "item", "items")
                ));
                true
            }
            Err(e) => {
                self.status_toast = Some(format!("Could not delete tag: {e}"));
                false
            }
        }
    }

    /// Sets the group (and optionally the colour) of a tag.
    pub fn set_tag_group_now(&mut self, id: TagId, group: &str, color: Option<&str>) -> bool {
        if self.reject_if_read_only("change a tag group") {
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        match lib.set_tag_group(id, group, color) {
            Ok(()) => {
                self.reload_tag_catalog_async();
                if self.active_tag_group.is_some() {
                    self.refresh_live_query();
                }
                let group = group.trim();
                self.status_toast = Some(if group.is_empty() {
                    "Removed the tag from its group".to_string()
                } else {
                    format!("Tag group: {group}")
                });
                true
            }
            Err(e) => {
                self.status_toast = Some(format!("Could not set the group: {e}"));
                false
            }
        }
    }

    /// Opens the Create Tag Group dialog (blocked in Read-Only Mode).
    pub fn open_create_tag_group(&mut self) {
        if self.reject_if_read_only("create a tag group") {
            return;
        }
        self.open_dialog(Dialog::CreateTagGroup);
    }

    /// Opens the Rename Tag Group dialog for `id` (blocked in Read-Only Mode).
    pub fn open_rename_tag_group(&mut self, id: TagGroupId) {
        if self.reject_if_read_only("rename a tag group") {
            return;
        }
        if self.tag_group(id).is_none() {
            return;
        }
        self.open_dialog(Dialog::RenameTagGroup(id));
    }

    /// Opens the Delete Tag Group confirmation dialog for `id` (blocked in Read-Only Mode).
    pub fn open_delete_tag_group(&mut self, id: TagGroupId) {
        if self.reject_if_read_only("delete a tag group") {
            return;
        }
        if self.tag_group(id).is_none() {
            return;
        }
        self.open_dialog(Dialog::DeleteTagGroup(id));
    }

    /// Creates a tag group and refreshes the tag catalog & groups.
    pub fn create_tag_group_now(&mut self, name: &str, color: Option<&str>) -> bool {
        if self.reject_if_read_only("create a tag group") {
            return false;
        }
        let trimmed = name.trim();
        if trimmed.is_empty() {
            self.status_toast = Some("A tag group needs a name".to_string());
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        match lib.create_tag_group(trimmed, color) {
            Ok(group) => {
                self.reload_tag_catalog_async();
                self.status_toast = Some(format!("Created tag group “{}”", group.name));
                true
            }
            Err(e) => {
                self.status_toast = Some(format!("Could not create tag group: {e}"));
                false
            }
        }
    }

    /// Renames a tag group (and optionally updates its colour).
    pub fn rename_tag_group_now(
        &mut self,
        id: TagGroupId,
        new_name: &str,
        color: Option<&str>,
    ) -> bool {
        if self.reject_if_read_only("rename a tag group") {
            return false;
        }
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            self.status_toast = Some("A tag group needs a name".to_string());
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        match lib.rename_tag_group(id, trimmed, color) {
            Ok(group) => {
                self.reload_tag_catalog_async();
                self.status_toast = Some(format!("Renamed tag group to “{}”", group.name));
                true
            }
            Err(e) => {
                self.status_toast = Some(format!("Could not rename tag group: {e}"));
                false
            }
        }
    }

    /// Deletes a tag group, cleanly ungrouping its tags without deleting tags or items.
    pub fn delete_tag_group_now(&mut self, id: TagGroupId) -> bool {
        if self.reject_if_read_only("delete a tag group") {
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return false;
        };
        match lib.delete_tag_group(id) {
            Ok((name, ungrouped)) => {
                self.collapsed_tag_groups
                    .remove(&crate::state::TagSection::Group(id));
                let was_active = self.active_tag_group == Some(id);
                if was_active {
                    self.active_tag_group = None;
                }
                self.reload_tag_catalog_async();
                if was_active {
                    self.refresh_live_query();
                }
                self.status_toast = Some(if ungrouped == 0 {
                    format!("Deleted tag group “{name}”")
                } else {
                    format!(
                        "Deleted tag group “{name}” ({} ungrouped)",
                        plural(ungrouped, "tag", "tags")
                    )
                });
                true
            }
            Err(e) => {
                self.status_toast = Some(format!("Could not delete tag group: {e}"));
                false
            }
        }
    }

    /// A deleted or merged tag must not keep filtering the grid.
    fn drop_tag_from_filter(&mut self, tag: TagId) {
        use phoenix_core::TagPredicate;
        self.filter.tags = std::mem::take(&mut self.filter.tags)
            .into_iter()
            .filter_map(|p| match p {
                TagPredicate::Has(t)
                | TagPredicate::Not(t)
                | TagPredicate::HasExact(t)
                | TagPredicate::NotExact(t)
                    if t == tag =>
                {
                    None
                }
                TagPredicate::AnyOf(list) => {
                    let list: Vec<TagId> = list.into_iter().filter(|t| *t != tag).collect();
                    (!list.is_empty()).then_some(TagPredicate::AnyOf(list))
                }
                TagPredicate::AllOf(list) => {
                    let list: Vec<TagId> = list.into_iter().filter(|t| *t != tag).collect();
                    (!list.is_empty()).then_some(TagPredicate::AllOf(list))
                }
                other => Some(other),
            })
            .collect();
    }

    // ── Reloading ────────────────────────────────────────────────────────────────────────

    /// Re-reads the folder tree and the tag catalog (after folder moves / deletes, tag edits and
    /// imports), keeping each folder's direct item count and resolved cover, then refreshes the
    /// sidebar counters off-thread. The per-item counts are never re-read here: counting 1.5 M
    /// rows takes seconds, so callers that change a folder's contents pass the new direct count
    /// through [`Self::set_direct_count`] instead.
    pub fn reload_library_metadata(&mut self) {
        self.tree_generation = self.tree_generation.wrapping_add(1);
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let direct: HashMap<u32, u32> = self
            .folder_meta
            .iter()
            .map(|(id, meta)| (id.0, meta.direct_item_count))
            .collect();
        let tree = match lib.load_folder_tree(&direct) {
            Ok(tree) => tree,
            Err(e) => {
                self.status_toast = Some(format!("Could not reload the library: {e}"));
                return;
            }
        };
        self.apply_folder_tree(tree);
    }

    /// Swaps a freshly loaded folder tree and tag catalog in (keeping resolved covers) and
    /// refreshes everything derived from them.
    fn apply_folder_tree(&mut self, tree: crate::library::FolderTree) {
        self.apply_folder_tree_inner(tree, false);
    }

    fn apply_folder_tree_inner(&mut self, tree: crate::library::FolderTree, preserve_tags: bool) {
        let covers: HashMap<FolderId, PathBuf> = self
            .folder_meta
            .iter()
            .filter_map(|(id, meta)| meta.cover_path.clone().map(|p| (*id, p)))
            .collect();
        self.folders = tree.folders;
        self.folder_meta = tree.folder_meta;
        for (id, path) in covers {
            if let Some(meta) = self.folder_meta.get_mut(&id) {
                meta.cover_path = Some(path);
            }
        }
        if !preserve_tags {
            self.tag_catalog_generation = self.tag_catalog_generation.wrapping_add(1);
            self.tag_catalog = tree.tag_catalog;
            self.tag_groups = tree.tag_groups;
            self.tag_group_members = tree.tag_group_members;
            self.tag_parents = tree.tag_parents;
            self.touch_tag_tree();
            self.invalidate_tags_browser();
            if self.tags_browser_open {
                self.ensure_tags_browser_loaded();
            }
        }
        self.touch_folder_tree();
        self.refresh_subfolder_bar_pub();
        self.refresh_counts();
    }

    /// [`Self::reload_library_metadata`] without blocking the UI thread: the tree (54k folders)
    /// is read on a worker over a private connection and swapped in when it arrives. Requests
    /// coalesce; a result older than the newest request is dropped. Without a waker (tests,
    /// headless) it reloads inline.
    pub fn reload_library_metadata_async(&mut self) {
        let (Some(lib), Some(waker)) = (self.live_library.clone(), self.waker.clone()) else {
            // No worker UI (tests, headless): read inline, then lay the counts over it.
            self.reload_library_metadata();
            for (folder, count) in std::mem::take(&mut self.tree_pending_counts) {
                self.set_direct_count(folder, count);
            }
            return;
        };
        self.tree_generation += 1;
        let generation = self.tree_generation;
        let tag_catalog_generation = self.tag_catalog_generation;
        let snapshot: HashMap<u32, u32> = self
            .folder_meta
            .iter()
            .map(|(id, meta)| (id.0, meta.direct_item_count))
            .collect();
        let inbox = Arc::clone(&self.aux_inbox);
        self.tree_worker.submit(move || {
            let result = lib
                .load_folder_tree_off_thread(&snapshot)
                .map_err(|e| e.to_string());
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::FolderTree {
                    generation,
                    tag_catalog_generation,
                    snapshot,
                    result: Box::new(result),
                });
            waker();
        });
    }

    /// Re-reads only the tag catalog & tag groups (new tags or group edits, no folder changed),
    /// off the UI thread.
    pub fn reload_tag_catalog_async(&mut self) {
        self.tag_catalog_generation = self.tag_catalog_generation.wrapping_add(1);
        let generation = self.tag_catalog_generation;
        let (Some(lib), Some(waker)) = (self.live_library.clone(), self.waker.clone()) else {
            if let Some(lib) = self.live_library.clone()
                && let Ok((catalog, groups, members, parents)) = lib.load_tag_catalog_off_thread()
            {
                self.tag_catalog = catalog;
                self.tag_groups = groups;
                self.tag_group_members = members;
                self.tag_parents = parents;
                self.touch_tag_tree();
                self.invalidate_tags_browser();
                self.refresh_tag_recursive_counts();
                if self.tags_browser_open {
                    self.ensure_tags_browser_loaded();
                }
            }
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        self.tag_catalog_worker.submit(move || {
            if let Ok((catalog, groups, members, parents)) = lib.load_tag_catalog_off_thread() {
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::TagCatalog {
                        generation,
                        catalog,
                        groups,
                        members,
                        parents,
                    });
                waker();
            }
        });
    }

    /// Lands an off-thread folder-tree load (see [`Self::reload_library_metadata_async`]).
    pub(crate) fn apply_folder_tree_delivery(
        &mut self,
        generation: u64,
        tag_catalog_generation: u64,
        snapshot: HashMap<u32, u32>,
        result: Result<crate::library::FolderTree, String>,
    ) {
        if generation != self.tree_generation {
            return; // a newer request is on its way
        }
        let tree = match result {
            Ok(tree) => tree,
            Err(e) => {
                self.status_toast = Some(format!("Could not reload the library: {e}"));
                return;
            }
        };
        // Direct counts changed here since the snapshot (the UI adjusts them as items move):
        // the tree was built from older ones.
        let overrides: Vec<(FolderId, u32)> = self
            .folder_meta
            .iter()
            .filter(|(id, meta)| snapshot.get(&id.0) != Some(&meta.direct_item_count))
            .map(|(id, meta)| (*id, meta.direct_item_count))
            .collect();
        let pending = std::mem::take(&mut self.tree_pending_counts);
        // If a tag-only mutation or reload advanced `tag_catalog_generation` while the folder
        // tree was loading off-thread, keep the newer tag catalog instead of clobbering it.
        let preserve_tags = tag_catalog_generation != self.tag_catalog_generation;
        self.apply_folder_tree_inner(tree, preserve_tags);
        for (folder, count) in overrides {
            if self.folder_meta.contains_key(&folder) {
                self.set_direct_count(folder, count);
            }
        }
        for (folder, count) in pending {
            self.set_direct_count(folder, count);
        }
    }

    /// Records that `folder` now holds `count` items directly (one indexed count from the
    /// database) and folds the difference into the recursive counts of it and its ancestors.
    pub fn set_direct_count(&mut self, folder: FolderId, count: u32) {
        let current = self
            .folder_meta
            .get(&folder)
            .map_or(0, |m| m.direct_item_count);
        self.adjust_folder_counts(folder, i64::from(count) - i64::from(current));
    }

    fn apply_counts(&mut self, counts: LibraryCounts) {
        self.total_items = counts.total_items;
        self.favourites_count = counts.favourites;
        self.trash_count = counts.trash;
        self.unsorted_count = counts.unsorted;
        self.untagged_count = counts.untagged;
        self.recent_count = counts.total_items.min(5_000);
    }

    /// Re-reads the sidebar counters (excluding currently locked folders): on a worker thread in
    /// the interactive window (a COUNT over 1.5 M rows never blocks a frame), inline otherwise.
    pub fn refresh_counts(&mut self) {
        self.covers_empty.clear();
        self.invalidate_board_item_cache();
        self.counts_generation = self.counts_generation.wrapping_add(1);
        let generation = self.counts_generation;
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let locked_folders = self.locked_folder_ids_set();
        let Some(waker) = self.waker.clone() else {
            let counts = lib.library_counts_excluding(&locked_folders);
            self.apply_counts(counts);
            self.refresh_tag_recursive_counts();
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        self.counts_worker.submit(move || {
            let counts = lib.library_counts_excluding(&locked_folders);
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::Counts { generation, counts });
            waker();
        });
        // Runs independently on `tag_counts_worker` so ordinary counters are never blocked or
        // overwritten by recursive tag count queries.
        self.refresh_tag_recursive_counts();
    }

    /// Applies an off-thread counter refresh (see [`Self::refresh_counts`]).
    pub(crate) fn apply_counts_delivery(&mut self, counts: LibraryCounts) {
        self.apply_counts(counts);
    }

    // ── Import ───────────────────────────────────────────────────────────────────────────

    /// The folder an import files into: the open folder, when a plain folder view is showing.
    pub fn import_target_folder(&self) -> Option<FolderId> {
        (self.active_view == ActiveView::SetDetail
            && !self.trash_view
            && !self.untagged_only
            && !self.unsorted_only)
            .then_some(self.active_folder)
            .flatten()
    }

    /// Imports files (or folders of files) into Suzaku's own `uploads/` copy of the library:
    /// off-thread in the interactive window, with a progress banner; inline otherwise.
    pub fn import_paths(&mut self, paths: Vec<PathBuf>) {
        let folder = self.import_target_folder();
        self.start_import(paths, folder);
    }

    /// Imports raw clipboard image data (a screenshot, a browser's "Copy image") like any other
    /// file: into the open folder, deduplicated by content hash, with thumbnails and the usual
    /// toast. The PNG is written off the UI thread to a private temp folder that is removed as
    /// soon as the import has copied it, whatever the outcome. Unlike a file paste it is not
    /// queued behind a running Action or import: nothing would hold the bytes meanwhile, so the
    /// toast asks for the paste to be repeated.
    pub fn import_clipboard_image(&mut self, image: rune::ClipboardImage) {
        if self.reject_if_read_only("import pasted images") {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to import files".to_string());
            return;
        }
        if self.action_worker_busy() {
            self.status_toast =
                Some("An Action is running: paste the image again once it is done".to_string());
            return;
        }
        let name = clipboard_image_name(chrono::Local::now().naive_local());
        let temp_root = std::env::temp_dir();
        self.run_busy_task("Importing pasted image…", move |lib, folder| {
            let report = import_png_via_temp(lib, &temp_root, &name, image.png(), folder);
            TaskDone::Import {
                report: Box::new(report),
                folder,
            }
        });
    }

    /// [`Self::import_paths`] with an explicit target folder. Auto-Import passes `None` so a
    /// watched folder never files anything into whatever folder happens to be open.
    pub(crate) fn start_import(&mut self, paths: Vec<PathBuf>, folder: Option<FolderId>) {
        if self.reject_if_read_only("import files") {
            self.forget_pasted_sources(&paths);
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            self.status_toast = Some("Open a Suzaku library to import files".to_string());
            self.forget_pasted_sources(&paths);
            return;
        };
        if paths.is_empty() {
            return;
        }
        if self.action_worker_busy() {
            // An Action is writing: the import waits for it (the queue is drained by
            // `sync_auto_import` once the run is done) instead of being refused or lost.
            self.auto_import
                .queue_manual_import(lib.db_path.clone(), paths, folder);
            self.status_toast = Some("Queued: an Action is running".to_string());
            return;
        }
        if self.task_busy {
            if self.auto_import.import_in_flight {
                // Auto-Import is running: this import goes next instead of being refused.
                self.auto_import
                    .queue_manual_import(lib.db_path.clone(), paths, folder);
                self.status_toast = Some("Queued: Auto-Import is running".to_string());
            } else {
                self.status_toast = Some("An import or export is still running".to_string());
                self.forget_pasted_sources(&paths);
            }
            return;
        }
        let watch = self.auto_import.active.clone();
        let Some(waker) = self.waker.clone() else {
            let report = lib.import_files_with_watch(&paths, folder, watch.as_ref(), |_, _| {});
            self.finish_import(report, folder);
            return;
        };
        self.task_busy = true;
        self.progress_banner = Some(("Importing…".to_string(), 0.0));
        self.progress_cancellable = false;
        self.export_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let inbox = Arc::clone(&self.aux_inbox);
        std::thread::spawn(move || {
            let guard = TaskGuard::new(Arc::clone(&inbox), Arc::clone(&waker));
            let progress_inbox = Arc::clone(&inbox);
            let progress_waker = Arc::clone(&waker);
            let report =
                lib.import_files_with_watch(&paths, folder, watch.as_ref(), |done, total| {
                    // At most ~100 updates however many files there are.
                    if total > 0 && (done == total || done % (total / 100).max(1) == 0) {
                        progress_inbox
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(AuxDelivery::Progress {
                                label: format!("Importing {done} of {total}…"),
                                fraction: done as f32 / total as f32,
                            });
                        progress_waker();
                    }
                });
            guard.finish(TaskDone::Import {
                report: Box::new(report),
                folder,
            });
        });
    }

    /// Runs `work` under the shared busy flag with a progress banner: off-thread in the
    /// interactive window (the result arrives as [`AuxDelivery::Task`]), inline otherwise. Used
    /// by the image-edit exports, whose decode and encode can take a while on a big photo.
    pub(crate) fn run_busy_task(
        &mut self,
        banner: &str,
        work: impl FnOnce(&crate::library::LiveLibrary, Option<FolderId>) -> TaskDone + Send + 'static,
    ) {
        let Some(lib) = self.live_library.clone() else {
            self.status_toast = Some("Open a Suzaku library first".to_string());
            return;
        };
        if self.task_busy {
            self.status_toast = Some("An import or export is still running".to_string());
            return;
        }
        let folder = self.import_target_folder();
        let Some(waker) = self.waker.clone() else {
            let done = work(&lib, folder);
            self.finish_task(done);
            return;
        };
        self.task_busy = true;
        self.progress_banner = Some((banner.to_string(), 0.0));
        self.progress_cancellable = false;
        self.export_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let inbox = Arc::clone(&self.aux_inbox);
        std::thread::spawn(move || {
            let guard = TaskGuard::new(inbox, waker);
            let done = work(&lib, folder);
            guard.finish(done);
        });
    }

    /// Mirrors a finished import: new rows and counters appear, the toast says what happened.
    pub(crate) fn finish_import(&mut self, report: ImportReport, folder: Option<FolderId>) {
        self.task_busy = false;
        self.progress_banner = None;
        self.store_pasted_sources(&report);
        let imported = report.imported.len();
        if imported > 0 {
            self.spawn_ocr_backfill_if_allowed();
        }
        if (imported > 0 || report.funscripts_ingested > 0)
            && !self.is_read_only()
            && crate::funscript::enabled(self)
            && let Some(lib) = self.live_library.clone()
        {
            crate::funscript::automatch::trigger_background_scan(
                lib,
                report.imported.clone(),
                Some(self.locked_folder_ids_set()),
                self.waker.clone(),
            );
        }
        // A manual import is one Undo step (its items go to the Trash, the folders it created
        // go when nothing else is in them). Watched-folder imports run in the background and
        // are not part of the history. PureRef `.pur` board items are excluded from UndoImport
        // so undoing a drop cannot leave a created moodboard full of broken cards.
        let undo_items: Vec<ItemId> = if report.pureref_imports.is_empty() {
            report.imported.clone()
        } else {
            report
                .new_files
                .iter()
                .filter(|(p, _)| !phoenix_eagle::pureref::is_pureref_path(p))
                .map(|&(_, id)| id)
                .collect()
        };
        if !self.auto_import.import_in_flight
            && self.live_library.is_some()
            && (1..=UNDO_MAX_ITEMS).contains(&undo_items.len())
        {
            self.record_undo(
                format!("Import {}", plural(undo_items.len(), "file", "files")),
                Edit::UndoImport {
                    items: undo_items.clone(),
                    folders: report.folders_created.clone(),
                },
                Edit::RedoImport {
                    items: undo_items,
                    folders: Vec::new(),
                },
            );
        }
        let duplicates = report.duplicates.len();
        let nested = !report.folders_created.is_empty() || !report.folders_merged.is_empty();
        // Keep counts for new subfolders until the async tree containing them arrives.
        for (&folder, &count) in &report.watch_counts {
            self.set_direct_count(folder, count);
            if nested || self.tree_pending_counts.contains_key(&folder) {
                self.tree_pending_counts.insert(folder, count);
            }
        }
        if nested {
            self.reload_library_metadata_async();
        } else if imported > 0
            && (report.auto_filed_tags
                || self
                    .auto_import
                    .active
                    .as_ref()
                    .and_then(|job| job.source.rules.as_ref())
                    .is_some_and(|rules| !rules.tags.is_empty()))
        {
            self.reload_tag_catalog_async();
        }
        if imported > 0 || (duplicates > 0 && (folder.is_some() || nested)) {
            if let Some(lib) = self.live_library.clone() {
                if let Some(folder) = folder {
                    let count = lib.folder_direct_count(folder);
                    self.set_direct_count(folder, count);
                }
                for &fid in &report.auto_filed_folders {
                    let count = lib.folder_direct_count(fid);
                    self.set_direct_count(fid, count);
                }
            }
            self.refresh_counts();
            self.refresh_live_query();
        }
        let notices = self.prefs.notifications.clone();
        let auto = std::mem::take(&mut self.auto_import.import_in_flight);
        if !report.pureref_imports.is_empty() {
            // Persist any unsaved debounced edits on other boards before reloading `boards.json`.
            let _ = self.flush_dirty_boards_save();
            self.load_boards_from_library();
            if !auto && let Some(last) = report.pureref_imports.last() {
                self.open_board(&last.board_id);
            }
        }
        if auto {
            self.commit_auto_import(&report);
        } else if self.prefs.wd3_review_on_import
            && !self.is_read_only()
            && self.wd3_ready()
            && crate::plugins::is_plugin_enabled(self, crate::autotagger::PLUGIN_ID)
        {
            self.pending_tag_review.extend_from_slice(&report.imported);
        }
        let done_kind = if auto {
            crate::prefs_ext::NotifyKind::AutoImport
        } else {
            crate::prefs_ext::NotifyKind::Import
        };
        let mut parts = Vec::new();
        if !report.pureref_imports.is_empty() {
            let pur_new = report
                .new_files
                .iter()
                .filter(|(p, _)| phoenix_eagle::pureref::is_pureref_path(p))
                .count();
            let pur_dup = report
                .duplicate_files
                .iter()
                .filter(|(p, _)| phoenix_eagle::pureref::is_pureref_path(p))
                .count();
            let loose_imported = imported.saturating_sub(pur_new);
            let loose_duplicates = duplicates.saturating_sub(pur_dup);
            if notices.allows(done_kind) {
                parts.push(format_pureref_import_summary(&report.pureref_imports));
                if loose_imported > 0 {
                    parts.push(format!(
                        "Imported {}",
                        plural(loose_imported, "file", "files")
                    ));
                }
            }
            if loose_duplicates > 0 && notices.allows(crate::prefs_ext::NotifyKind::Duplicates) {
                parts.push(format!("{loose_duplicates} already in the library"));
            }
        } else {
            if imported > 0 && notices.allows(done_kind) {
                parts.push(format!("Imported {}", plural(imported, "file", "files")));
            }
            if duplicates > 0 && notices.allows(crate::prefs_ext::NotifyKind::Duplicates) {
                parts.push(format!("{duplicates} already in the library"));
            }
        }
        if report.funscripts_ingested > 0 && notices.allows(done_kind) {
            parts.push(format!(
                "Imported {} into funscript pool",
                plural(report.funscripts_ingested, "funscript", "funscripts")
            ));
        }
        if !report.folders_created.is_empty() && notices.allows(done_kind) {
            parts.push(format!(
                "{} created",
                plural(report.folders_created.len(), "folder", "folders")
            ));
        }
        if !report.folders_merged.is_empty() && notices.allows(done_kind) {
            parts.push(format!(
                "merged into {} that already existed",
                plural(report.folders_merged.len(), "folder", "folders")
            ));
        }
        if !report.failed.is_empty() {
            let (path, reason) = &report.failed[0];
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
            parts.push(format!("{} failed ({name}: {reason})", report.failed.len()));
        }
        let silenced = (imported + duplicates + report.funscripts_ingested > 0
            || !report.pureref_imports.is_empty())
            && parts.is_empty();
        // A watched folder with nothing new is never worth a toast.
        let nothing_new = auto
            && imported
                + duplicates
                + report.funscripts_ingested
                + report.failed.len()
                + report.pureref_imports.len()
                == 0;
        if silenced || nothing_new {
            return;
        }
        self.status_toast = Some(if parts.is_empty() {
            "Nothing to import".to_string()
        } else {
            parts.join(" · ")
        });
    }

    /// Drops the source URLs of pasted downloads an import refused (it will never report them).
    fn forget_pasted_sources(&mut self, paths: &[PathBuf]) {
        if self.pasted_sources.is_empty() {
            return;
        }
        for path in paths {
            self.pasted_sources.remove(path);
        }
    }

    /// Gives each item imported from a pasted URL that URL as its source, and forgets the
    /// pasted files this import took (imported, already in the library or failed).
    pub(crate) fn store_pasted_sources(&mut self, report: &ImportReport) {
        if self.pasted_sources.is_empty() {
            return;
        }
        let sources: Vec<(ItemId, Option<String>)> = report
            .new_files
            .iter()
            .filter_map(|(path, id)| Some((*id, Some(self.pasted_sources.remove(path)?))))
            .collect();
        // An existing item keeps its own source: a pasted copy of it changes nothing.
        for (path, _) in &report.duplicate_files {
            self.pasted_sources.remove(path);
        }
        for (path, _) in &report.failed {
            self.pasted_sources.remove(path);
        }
        if sources.is_empty() {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        if let Err(e) = lib.set_urls_batch(&sources) {
            self.status_toast = Some(format!("Could not save the pasted URLs: {e}"));
        }
    }

    // ── Export ───────────────────────────────────────────────────────────────────────────

    /// Writes the selected items to `dest` (a folder for [`ExportKind::Files`], a file
    /// otherwise): off-thread in the interactive window, inline otherwise.
    pub fn run_export(&mut self, kind: ExportKind, dest: PathBuf) {
        let Some(_lib) = self.live_library.as_ref() else {
            self.status_toast = Some("Open a Suzaku library to export".to_string());
            return;
        };
        let ids = self.selection_ids();
        if ids.is_empty() {
            self.status_toast = Some("Select items to export".to_string());
            return;
        }
        let locked_folders: HashSet<FolderId> = self.locked_folder_ids_set().into_iter().collect();
        self.run_export_ids(kind, ids, locked_folders, dest);
    }

    /// Exports `folder_id` (and its unlocked subtree) as a `.eaglepack` archive at `dest`.
    pub fn export_folder_eaglepack(&mut self, folder_id: FolderId, dest: PathBuf) {
        let Some(lib) = self.live_library.clone() else {
            self.status_toast = Some("Open a Suzaku library to export".to_string());
            return;
        };
        if self.is_folder_locked(folder_id) {
            self.status_toast =
                Some("Unlock the password-protected folder before exporting it".to_string());
            return;
        }
        let locked_folders: HashSet<FolderId> = self.locked_folder_ids_set().into_iter().collect();
        match lib.folder_subtree_item_ids(folder_id, &locked_folders) {
            Ok(ids) if ids.is_empty() => {
                self.status_toast = Some("No exportable items in this folder".to_string());
            }
            Ok(ids) => self.run_export_ids(ExportKind::EaglePack, ids, locked_folders, dest),
            Err(e) => {
                self.status_toast = Some(format!("Could not export folder: {e}"));
            }
        }
    }

    /// Opens a Save dialog to export `folder_id` as a `.eaglepack` archive.
    pub fn begin_export_folder_eaglepack(&mut self, folder_id: FolderId, tx: &mut Tx) {
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to export".to_string());
            return;
        }
        if self.is_folder_locked(folder_id) {
            self.status_toast =
                Some("Unlock the password-protected folder before exporting it".to_string());
            return;
        }
        let default_name = self
            .folder(folder_id)
            .map(|f| format!("{}.eaglepack", f.name.trim()))
            .filter(|n| n != ".eaglepack")
            .unwrap_or_else(|| "suzaku-folder.eaglepack".to_string());
        tx.save_file(
            FileDialogOptions {
                title: "Export folder as .eaglepack archive".to_string(),
                file_name: Some(default_name),
                ..FileDialogOptions::default()
            }
            .filter("Archive (.eaglepack)", &["eaglepack"]),
            move |s: &mut DesktopState, result, _tx| match result {
                Ok(Some(dest)) => s.export_folder_eaglepack(folder_id, dest),
                Ok(None) => {}
                Err(_) => {
                    if let Some(dir) = s.default_export_dir() {
                        let dest = dir.join(format!("suzaku-folder-{}.eaglepack", now_ms()));
                        s.export_folder_eaglepack(folder_id, dest);
                    }
                }
            },
        );
    }

    fn run_export_ids(
        &mut self,
        kind: ExportKind,
        ids: Vec<ItemId>,
        locked_folders: HashSet<FolderId>,
        dest: PathBuf,
    ) {
        let Some(lib) = self.live_library.clone() else {
            self.status_toast = Some("Open a Suzaku library to export".to_string());
            return;
        };
        if self.task_busy {
            self.status_toast = Some("An import or export is still running".to_string());
            return;
        }
        let Some(waker) = self.waker.clone() else {
            let message = export_now(
                &lib,
                kind,
                &ids,
                &locked_folders,
                &dest,
                None,
                &mut |_, _| {},
            );
            self.status_toast = Some(message);
            return;
        };
        self.task_busy = true;
        self.progress_banner = Some(("Exporting…".to_string(), 0.0));
        self.progress_cancellable = true;
        self.export_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = Arc::clone(&self.export_cancel);
        let inbox = Arc::clone(&self.aux_inbox);
        std::thread::spawn(move || {
            let guard = TaskGuard::new(Arc::clone(&inbox), Arc::clone(&waker));
            let progress_inbox = Arc::clone(&inbox);
            let progress_waker = Arc::clone(&waker);
            let message = export_now(
                &lib,
                kind,
                &ids,
                &locked_folders,
                &dest,
                Some(&cancel),
                &mut |done, total| {
                    if total > 0 {
                        progress_inbox
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(AuxDelivery::Progress {
                                label: format!("Exporting {done} of {total}…"),
                                fraction: done as f32 / total as f32,
                            });
                        progress_waker();
                    }
                },
            );
            guard.finish(TaskDone::Export { message });
        });
    }

    /// Signals the active export worker to stop promptly.
    pub fn cancel_active_export(&mut self) {
        if !self.progress_cancellable {
            return;
        }
        self.export_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.progress_cancellable = false;
        if let Some((label, _)) = self.progress_banner.as_mut() {
            *label = "Cancelling export…".to_string();
        }
    }

    /// Applies a finished background task (see [`AuxDelivery::Task`]).
    pub(crate) fn finish_task(&mut self, done: TaskDone) {
        self.export_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match done {
            TaskDone::Import { report, folder } => {
                self.progress_cancellable = false;
                self.finish_import(*report, folder);
            }
            TaskDone::Export { message } | TaskDone::Aborted { message } => {
                if self.auto_import.import_in_flight {
                    self.auto_import.abort_batch();
                }
                self.task_busy = false;
                self.progress_banner = None;
                self.progress_cancellable = false;
                self.status_toast = Some(message);
            }
            TaskDone::ThumbnailUpdated {
                item_id,
                old_path,
                new_path,
                message,
                undo,
            } => {
                self.task_busy = false;
                self.progress_banner = None;
                self.progress_cancellable = false;
                self.apply_thumbnail_ui_update(item_id, old_path.as_ref(), new_path);
                if let Some(undo) = undo {
                    let (label, before, after) = *undo;
                    self.record_undo(
                        label,
                        Edit::Thumbnail(item_id, Box::new(before)),
                        Edit::Thumbnail(item_id, Box::new(after)),
                    );
                }
                self.status_toast = Some(message);
            }
        }
    }

    /// Invalidates asset caches and updates UI state after a thumbnail change, reset, or undo.
    fn apply_thumbnail_ui_update(
        &mut self,
        item_id: ItemId,
        old_path: Option<&PathBuf>,
        new_path: Option<PathBuf>,
    ) {
        self.invalidate_board_item_metadata_only();
        if let Some(old) = old_path {
            crate::assets::invalidate_cached_path(old);
        }
        match new_path {
            Some(path) => {
                crate::assets::invalidate_cached_path(&path);
                self.item_media_paths.insert(item_id, (path.clone(), 0));
                if let Some(ref mut extra) = self.inspector_extra
                    && self.selected_item == Some(item_id)
                {
                    extra.thumb_path = Some(path);
                }
            }
            None => {
                self.item_media_paths.remove(&item_id);
                if let Some(ref mut extra) = self.inspector_extra
                    && self.selected_item == Some(item_id)
                {
                    extra.thumb_path = None;
                }
            }
        }
        self.refresh_live_query();
        if self.selected_item == Some(item_id) {
            self.select_single(item_id);
        }
    }

    /// Returns `true` (and sets a status toast) when `self.trash_view` is active.
    pub(crate) fn reject_if_in_trash_view(&mut self, action: &str) -> bool {
        if self.trash_view {
            self.status_toast = Some(format!(
                "Restore this item from the Trash before trying to {action}"
            ));
            return true;
        }
        false
    }

    /// Returns `true` (and sets a status toast) when any item in `ids` belongs to a currently
    /// locked folder. Fails closed on storage errors or missing metadata when locked folders exist.
    pub(crate) fn reject_if_any_item_locked(&mut self, ids: &[ItemId], action: &str) -> bool {
        if ids.is_empty() {
            return false;
        }
        let locked_folders = self.locked_folder_ids_set();
        if locked_folders.is_empty() {
            return false;
        }
        let locked_set: HashSet<FolderId> = locked_folders.into_iter().collect();
        let any_locked = if let Some(ref lib) = self.live_library {
            match lib.locked_item_ids_among(ids, &locked_set) {
                Ok(locked_items) => !locked_items.is_empty(),
                Err(_) => true,
            }
        } else if self
            .active_folder
            .is_some_and(|fid| locked_set.contains(&fid))
        {
            true
        } else {
            ids.iter().any(|&id| {
                if let Some(ref detail) = self.selected_item_detail
                    && detail.id == id
                {
                    detail.folders.iter().any(|fid| locked_set.contains(fid))
                } else if let Some(summary) = self.store.get_by_id(id) {
                    summary.folders.iter().any(|fid| locked_set.contains(fid))
                } else {
                    true
                }
            })
        };
        if any_locked {
            self.status_toast = Some(format!(
                "Unlock the password-protected folder before trying to {action}"
            ));
        }
        any_locked
    }

    /// Returns `true` (and sets a status toast) when `id` belongs to a currently locked folder.
    /// Fails closed on storage errors or missing metadata when locked folders exist.
    pub(crate) fn reject_if_item_locked(&mut self, id: ItemId, action: &str) -> bool {
        self.reject_if_any_item_locked(&[id], action)
    }

    /// Opens a file picker to choose a custom thumbnail image for `id` (works for any item,
    /// including non-previewable files and adopted Eagle items without modifying Eagle's files).
    pub fn pick_custom_thumbnail(&mut self, id: ItemId, tx: &mut Tx) {
        if self.reject_if_item_edit_blocked("set a custom thumbnail")
            || self.reject_if_in_trash_view("set a custom thumbnail")
            || self.reject_if_item_locked(id, "set a custom thumbnail")
        {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to set a custom thumbnail".to_string());
            return;
        }
        let options = FileDialogOptions {
            title: "Choose a custom thumbnail image…".to_string(),
            ..FileDialogOptions::default()
        }
        .filter(
            "Images",
            &[
                "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "svg", "psd", "heic",
                "heif", "avif", "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "pef", "raf",
                "srw",
            ],
        );
        tx.open_file(
            options,
            move |s: &mut DesktopState, result, _tx| match result {
                Ok(Some(path)) => s.set_custom_thumbnail_from_path(id, path),
                Ok(None) => {}
                Err(_) => {
                    s.status_toast = Some("No file dialog is available on this system".to_string());
                }
            },
        );
    }

    /// Sets `image_path` as the custom thumbnail for item `id` off the UI thread.
    pub fn set_custom_thumbnail_from_path(&mut self, id: ItemId, image_path: PathBuf) {
        if self.reject_if_item_edit_blocked("set a custom thumbnail")
            || self.reject_if_in_trash_view("set a custom thumbnail")
            || self.reject_if_item_locked(id, "set a custom thumbnail")
        {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to set a custom thumbnail".to_string());
            return;
        }
        self.run_busy_task("Updating thumbnail…", move |lib, _folder| {
            match lib.set_custom_thumbnail_from_path(id, &image_path) {
                Ok(updated) => TaskDone::ThumbnailUpdated {
                    item_id: updated.item_id,
                    old_path: updated.old_path,
                    new_path: updated.new_path,
                    message: "Updated custom thumbnail".to_string(),
                    undo: updated
                        .undo_before
                        .zip(updated.undo_after)
                        .map(|(before, after)| {
                            Box::new(("Set custom thumbnail".to_string(), before, after))
                        }),
                },
                Err(e) => TaskDone::Aborted {
                    message: format!("Could not set custom thumbnail: {e}"),
                },
            }
        });
    }

    /// Resets any custom thumbnail or video cover on `id` back to the default auto-generated
    /// thumbnail/poster, perceptual hash, and palette off the UI thread.
    pub fn reset_custom_thumbnail(&mut self, id: ItemId) {
        if self.reject_if_item_edit_blocked("reset the thumbnail")
            || self.reject_if_in_trash_view("reset the thumbnail")
            || self.reject_if_item_locked(id, "reset the thumbnail")
        {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to reset a thumbnail".to_string());
            return;
        }
        self.run_busy_task("Resetting thumbnail…", move |lib, _folder| {
            match lib.reset_custom_thumbnail(id) {
                Ok(updated) => TaskDone::ThumbnailUpdated {
                    item_id: updated.item_id,
                    old_path: updated.old_path,
                    new_path: updated.new_path,
                    message: "Restored original thumbnail".to_string(),
                    undo: updated
                        .undo_before
                        .zip(updated.undo_after)
                        .map(|(before, after)| {
                            Box::new(("Reset thumbnail".to_string(), before, after))
                        }),
                },
                Err(e) => TaskDone::Aborted {
                    message: format!("Could not reset thumbnail: {e}"),
                },
            }
        });
    }

    /// Captures the active video frame at `pos_ms` and sets it as the item's cover thumbnail.
    pub fn set_video_poster_frame(&mut self, id: ItemId, pos_ms: u64) {
        if self.reject_if_item_edit_blocked("set a video cover")
            || self.reject_if_in_trash_view("set a video cover")
            || self.reject_if_item_locked(id, "set a video cover")
        {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to set a video cover".to_string());
            return;
        }
        let Some(source) = self.viewer_original_path(id) else {
            self.status_toast = Some("No file on disk for this video".to_string());
            return;
        };
        if !phoenix_media::video::ffmpeg_available() {
            self.status_toast = Some("Setting a video cover needs ffmpeg on the PATH".to_string());
            return;
        }
        let stamp = crate::viewer::format_timecode(pos_ms);
        self.run_busy_task("Setting video cover…", move |lib, _folder| {
            let pipeline = phoenix_media::video::FfmpegVideoPipeline::new();
            let frame = match pipeline.extract_scrub_frame(&source, pos_ms as f64 / 1000.0, 2048) {
                Ok(frame) => frame,
                Err(e) => {
                    return TaskDone::Aborted {
                        message: format!("Could not capture video frame: {e}"),
                    };
                }
            };
            let Some(rgba) = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba)
            else {
                return TaskDone::Aborted {
                    message: "Could not capture video frame: bad pixel data".to_string(),
                };
            };
            let img = image::DynamicImage::ImageRgba8(rgba);
            match lib.set_custom_thumbnail_from_image(id, &img) {
                Ok(updated) => TaskDone::ThumbnailUpdated {
                    item_id: updated.item_id,
                    old_path: updated.old_path,
                    new_path: updated.new_path,
                    message: format!("Set frame at {stamp} as video cover"),
                    undo: updated
                        .undo_before
                        .zip(updated.undo_after)
                        .map(|(before, after)| {
                            Box::new(("Set video cover".to_string(), before, after))
                        }),
                },
                Err(e) => TaskDone::Aborted {
                    message: format!("Could not save video cover: {e}"),
                },
            }
        });
    }

    // ── File dialogs ─────────────────────────────────────────────────────────────────────

    /// Ctrl+I / the Import buttons: the OS file picker (several files), then the import. Where no
    /// picker exists the "paste paths" dialog opens instead; dropping files on the window works
    /// everywhere.
    pub fn begin_import(&mut self, tx: &mut Tx) {
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to import files".to_string());
            return;
        }
        let options = FileDialogOptions {
            title: "Import files into Suzaku".to_string(),
            ..FileDialogOptions::default()
        };
        tx.open_files(options, |s: &mut DesktopState, result, _tx| match result {
            Ok(Some(paths)) => s.import_paths(paths),
            Ok(None) => {}
            Err(_) => s.open_dialog(Dialog::ImportPaths),
        });
    }

    /// Opens the OS file picker filtered to `.eaglepack` archives and imports them.
    pub fn begin_import_eaglepack(&mut self, tx: &mut Tx) {
        if self.reject_if_read_only("import .eaglepack archives") {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to import archives".to_string());
            return;
        }
        let options = FileDialogOptions {
            title: "Import .eaglepack archive into Suzaku".to_string(),
            ..FileDialogOptions::default()
        }
        .filter("Archive (.eaglepack)", &["eaglepack"]);
        tx.open_files(options, |s: &mut DesktopState, result, _tx| match result {
            Ok(Some(paths)) => s.import_paths(paths),
            Ok(None) => {}
            Err(_) => s.open_dialog(Dialog::ImportPaths),
        });
    }

    /// Opens the OS file picker filtered to PureRef `.pur` scene files and imports them as
    /// Suzaku moodboards.
    pub fn begin_import_pureref(&mut self, tx: &mut Tx) {
        if self.reject_if_read_only("import PureRef boards") {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to import PureRef boards".to_string());
            return;
        }
        let options = FileDialogOptions {
            title: "Import PureRef (.pur) board into Suzaku".to_string(),
            ..FileDialogOptions::default()
        }
        .filter("PureRef scene (.pur)", &["pur"]);
        tx.open_files(options, |s: &mut DesktopState, result, _tx| match result {
            Ok(Some(paths)) => s.import_paths(paths),
            Ok(None) => {}
            Err(_) => s.open_dialog(Dialog::ImportPaths),
        });
    }

    /// Opens the folder / save dialog of an export and runs it on the answer. Without an OS
    /// dialog the export lands in `<data_dir>/exports/` and the toast says where.
    pub fn begin_export(&mut self, kind: ExportKind, tx: &mut Tx) {
        if self.selection_count() == 0 {
            self.status_toast = Some("Select items to export".to_string());
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to export".to_string());
            return;
        }
        let library = self.live_library.as_ref().map(Arc::downgrade);
        let expected = matches!(kind, ExportKind::Images(_)).then(|| self.selection_ids());
        let on_answer = move |s: &mut DesktopState,
                              result: Result<Option<PathBuf>, rune::FileDialogError>,
                              _tx: &mut Tx| {
            if matches!(result, Ok(None)) {
                return;
            }
            if let Some(ids) = &expected
                && (s.lock.locked
                    || !library
                        .as_ref()
                        .zip(s.live_library.as_ref())
                        .is_some_and(|(old, current)| old.ptr_eq(&Arc::downgrade(current)))
                    || *ids != s.selection_ids())
            {
                s.status_toast =
                    Some("Export cancelled. Recheck the library and selection.".into());
                return;
            }
            match result {
                Ok(Some(dest)) => s.run_export(kind, dest),
                Ok(None) => {}
                Err(_) => s.export_without_dialog(kind),
            }
        };
        match kind {
            ExportKind::Files | ExportKind::Images(_) => tx.open_folder(
                FileDialogOptions {
                    title: if kind == ExportKind::Files {
                        "Export the originals to…"
                    } else {
                        "Export image copies to…"
                    }
                    .to_string(),
                    ..FileDialogOptions::default()
                },
                on_answer,
            ),
            ExportKind::Csv => tx.save_file(
                FileDialogOptions {
                    title: "Export metadata as CSV".to_string(),
                    file_name: Some("suzaku-export.csv".to_string()),
                    ..FileDialogOptions::default()
                }
                .filter("CSV", &["csv"]),
                on_answer,
            ),
            ExportKind::Markdown => tx.save_file(
                FileDialogOptions {
                    title: "Export a Markdown catalog".to_string(),
                    file_name: Some("suzaku-export.md".to_string()),
                    ..FileDialogOptions::default()
                }
                .filter("Markdown", &["md"]),
                on_answer,
            ),
            ExportKind::EagleLibrary => tx.open_folder(
                FileDialogOptions {
                    title: "Export as a .library folder into…".to_string(),
                    ..FileDialogOptions::default()
                },
                on_answer,
            ),
            ExportKind::EaglePack => tx.save_file(
                FileDialogOptions {
                    title: "Export as .eaglepack archive".to_string(),
                    file_name: Some("suzaku-export.eaglepack".to_string()),
                    ..FileDialogOptions::default()
                }
                .filter("Archive (.eaglepack)", &["eaglepack"]),
                on_answer,
            ),
        }
    }

    /// Exports into `<data_dir>/exports/` when no OS dialog can ask for a destination.
    pub fn export_without_dialog(&mut self, kind: ExportKind) {
        let Some(dir) = self.default_export_dir() else {
            return;
        };
        let stamp = now_ms();
        let dest = match kind {
            ExportKind::Files | ExportKind::Images(_) => dir.join(format!("suzaku-export-{stamp}")),
            ExportKind::Csv => dir.join(format!("suzaku-export-{stamp}.csv")),
            ExportKind::Markdown => dir.join(format!("suzaku-export-{stamp}.md")),
            ExportKind::EagleLibrary => dir.join(format!("suzaku-export-{stamp}.library")),
            ExportKind::EaglePack => dir.join(format!("suzaku-export-{stamp}.eaglepack")),
        };
        self.run_export(kind, dest);
    }

    /// The folder exports fall back to when the OS file dialog is unavailable.
    pub fn default_export_dir(&self) -> Option<PathBuf> {
        self.live_library
            .as_ref()
            .map(|lib| lib.data_dir().join("exports"))
    }
}

/// Runs one export and describes the outcome in a sentence.
fn export_now(
    lib: &crate::library::LiveLibrary,
    kind: ExportKind,
    ids: &[ItemId],
    locked_folders: &HashSet<FolderId>,
    dest: &std::path::Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: &mut dyn FnMut(usize, usize),
) -> String {
    match kind {
        ExportKind::Images(options) => {
            image_export::run_cancellable(lib, ids, dest, options, cancel, progress)
                .unwrap_or_else(|e| format!("Could not export images: {e}"))
        }
        ExportKind::Files => match lib.export_files_cancellable(ids, dest, cancel, progress) {
            Ok(report) => {
                let mut message = format!(
                    "Exported {} to {}",
                    plural(report.copied, "file", "files"),
                    dest.display()
                );
                if report.edited > 0 {
                    message.push_str(&format!(
                        " · {} written with their edits, re-encoded from the original (originals untouched)",
                        report.edited
                    ));
                }
                if report.edit_fallbacks > 0 {
                    message.push_str(&format!(
                        " · {} could not be rendered, so the UNEDITED original was copied",
                        report.edit_fallbacks
                    ));
                }
                if report.missing > 0 {
                    message.push_str(&format!(" · {} missing or unverified", report.missing));
                }
                if report.failed > 0 {
                    message.push_str(&format!(" · {} failed", report.failed));
                }
                message
            }
            Err(e) => format!("Could not export files: {e}"),
        },
        ExportKind::EagleLibrary => {
            let library = eagle_library_destination(dest);
            match lib.export_eagle_library_cancellable(ids, &library, cancel, progress) {
                Ok(report) => {
                    let mut message = format!(
                        "Exported {} as a .library folder to {}",
                        plural(report.items, "item", "items"),
                        report.library.display()
                    );
                    if report.missing > 0 {
                        message.push_str(&format!(" · {} missing or unverified", report.missing));
                    }
                    message
                }
                Err(e) if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) => {
                    let _ = e;
                    "Export cancelled".to_string()
                }
                Err(e) => format!("Could not export the .library folder: {e}"),
            }
        }
        ExportKind::EaglePack => {
            let archive = eaglepack_destination(dest);
            match lib.export_eaglepack_cancellable(ids, &archive, locked_folders, cancel, progress)
            {
                Ok(report) => {
                    let mut message = format!(
                        "Exported {} as .eaglepack to {}",
                        plural(report.items, "item", "items"),
                        report.archive.display()
                    );
                    if report.excluded_locked > 0 {
                        message.push_str(&format!(
                            " · {} skipped (locked folder)",
                            report.excluded_locked
                        ));
                    }
                    if report.missing > 0 {
                        message.push_str(&format!(" · {} missing or unverified", report.missing));
                    }
                    message
                }
                Err(e) if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) => {
                    let _ = e;
                    "Export cancelled".to_string()
                }
                Err(e) => format!("Could not export .eaglepack archive: {e}"),
            }
        }
        ExportKind::Csv | ExportKind::Markdown => {
            if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(parent);
            }
            let result = if kind == ExportKind::Csv {
                lib.export_csv(ids, dest)
            } else {
                lib.export_markdown(ids, dest)
            };
            match result {
                Ok(count) => format!(
                    "Exported {} to {}",
                    plural(count, "item", "items"),
                    dest.display()
                ),
                Err(e) => format!("Could not export: {e}"),
            }
        }
    }
}

/// Ensures `.eaglepack` exports end with the `.eaglepack` extension.
pub(crate) fn eaglepack_destination(picked: &std::path::Path) -> PathBuf {
    if phoenix_eagle::eaglepack::is_eaglepack_path(picked) {
        return picked.to_path_buf();
    }
    let mut os = picked.as_os_str().to_os_string();
    os.push(".eaglepack");
    PathBuf::from(os)
}

/// Formats a concise user-facing summary toast for one or more imported PureRef `.pur` boards.
pub(crate) fn format_pureref_import_summary(
    reports: &[crate::library::PurerefImportReport],
) -> String {
    let total_images: usize = reports.iter().map(|r| r.imported_images).sum();
    let total_reused: usize = reports.iter().map(|r| r.deduplicated_images).sum();
    let total_notes: usize = reports.iter().map(|r| r.imported_notes).sum();
    let missing_linked: usize = reports.iter().map(|r| r.missing_linked).sum();
    let unsafe_linked: usize = reports.iter().map(|r| r.unsafe_linked).sum();
    let drawings: usize = reports.iter().map(|r| r.unsupported_drawings).sum();
    let crops: usize = reports.iter().map(|r| r.non_rectangular_crops).sum();
    let truncated: usize = reports.iter().map(|r| r.truncated_items).sum();
    let unknown: usize = reports.iter().map(|r| r.unknown_elements).sum();
    let failed_images: usize = reports.iter().map(|r| r.failed_images).sum();

    let head = if reports.len() == 1 {
        format!("Imported PureRef board “{}”", reports[0].board_name)
    } else {
        format!("Imported {} PureRef boards", reports.len())
    };

    let mut counts = Vec::new();
    if total_images > 0 {
        if total_reused > 0 {
            counts.push(format!(
                "{} ({total_reused} reused)",
                plural(total_images, "image", "images")
            ));
        } else {
            counts.push(plural(total_images, "image", "images"));
        }
    }
    if total_notes > 0 {
        counts.push(plural(total_notes, "note", "notes"));
    }

    let mut skips = Vec::new();
    if missing_linked > 0 {
        skips.push(format!("{missing_linked} missing linked"));
    }
    if unsafe_linked > 0 {
        skips.push(format!("{unsafe_linked} unsafe linked"));
    }
    if drawings > 0 {
        skips.push(plural(
            drawings,
            "unsupported drawing",
            "unsupported drawings",
        ));
    }
    if truncated > 0 {
        skips.push(format!("{truncated} past board limit"));
    }
    if unknown > 0 {
        skips.push(plural(unknown, "unknown element", "unknown elements"));
    }
    if failed_images > 0 {
        skips.push(plural(
            failed_images,
            "unreadable image",
            "unreadable images",
        ));
    }

    let mut out = if counts.is_empty() {
        head
    } else {
        format!("{head} ({})", counts.join(", "))
    };
    if !skips.is_empty() {
        out.push_str(&format!(" · skipped {}", skips.join(", ")));
    }
    if crops > 0 {
        out.push_str(&format!(
            " · {} imported uncropped",
            plural(crops, "non-rectangular crop", "non-rectangular crops")
        ));
    }
    out
}

/// Where an Eagle export goes: `picked` itself when it is a `*.library` folder, otherwise a new
/// `Suzaku Export.library` inside it (`Suzaku Export (2).library`, … when taken), because the
/// exporter only writes into a missing or empty folder.
pub(crate) fn eagle_library_destination(picked: &std::path::Path) -> PathBuf {
    let is_library = picked
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("library"));
    if is_library {
        return picked.to_path_buf();
    }
    let mut candidate = picked.join("Suzaku Export.library");
    let mut n = 2;
    while candidate.exists() {
        candidate = picked.join(format!("Suzaku Export ({n}).library"));
        n += 1;
    }
    candidate
}

/// The file name a pasted clipboard image is imported under, e.g.
/// `Pasted image 2026-12-18 at 14.03.22.png` (no `:` so it is valid on every platform).
pub(crate) fn clipboard_image_name(now: chrono::NaiveDateTime) -> String {
    now.format("Pasted image %Y-%m-%d at %H.%M.%S.png")
        .to_string()
}

/// Writes `png` as `name` into a fresh owner-only (0700 on Unix), randomly named folder under
/// `temp_root`, so other local users cannot read a pasted image while it is imported. The folder
/// is removed when the returned [`tempfile::TempDir`] drops.
pub(crate) fn write_private_temp_image(
    temp_root: &std::path::Path,
    name: &str,
    png: &[u8],
) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("suzaku-clipboard-");
    // tempfile creates folders with the process umask (often 0755) unless told otherwise.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir_in(temp_root)?;
    let path = dir.path().join(name);
    std::fs::write(&path, png)?;
    Ok((dir, path))
}

/// Writes `png` as `name` into a private temp folder under `temp_root`, imports it into
/// `folder` and removes the folder again on every path (the import copies the file into the
/// library).
pub(crate) fn import_png_via_temp(
    lib: &crate::library::LiveLibrary,
    temp_root: &std::path::Path,
    name: &str,
    png: &[u8],
    folder: Option<FolderId>,
) -> ImportReport {
    match write_private_temp_image(temp_root, name, png) {
        // `_dir` lives until the import returns, then removes the folder (also on a panic).
        Ok((_dir, path)) => lib.import_files(&[path], folder, |_, _| {}),
        Err(e) => ImportReport {
            failed: vec![(
                PathBuf::from(name),
                format!("cannot write the pasted image: {e}"),
            )],
            ..ImportReport::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LiveLibrary;
    use crate::library::tests::{seed_many_items, seeded_library};
    use phoenix_core::SortDir;
    use rune::TextEdit;

    fn live(tag: &str) -> (DesktopState, PathBuf) {
        let (lib, dir) = seeded_library(tag);
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            folders: boot.folders,
            folder_meta: boot.folder_meta,
            tag_catalog: boot.tag_catalog,
            total_items: boot.total_items,
            trash_count: boot.trash_count,
            active_view: ActiveView::AllItems,
            ..DesktopState::default()
        };
        state.refresh_live_query();
        (state, dir)
    }

    fn lib(state: &DesktopState) -> Arc<LiveLibrary> {
        state.live_library.clone().expect("live library")
    }

    fn edit_state(state: &DesktopState, id: u32) -> ItemEditState {
        lib(state)
            .item_edit_states(&[ItemId(id)])
            .remove(&ItemId(id))
            .expect("row")
    }

    fn ids(list: &[u32]) -> Vec<ItemId> {
        list.iter().map(|i| ItemId(*i)).collect()
    }

    #[test]
    fn tile_notes_follow_edits_undo_and_redo() {
        let (mut s, dir) = live("note-cache");
        // What a tile's note fetch does: read the current notes into the cache.
        let refill = |s: &DesktopState| {
            let rows = lib(s).annotations_for(&[1]);
            s.annotations.fill(&[1], rows);
        };
        refill(&s);
        assert_eq!(s.annotations.get_or_want(ItemId(1)), Some(None));
        s.apply_item_annotation(ItemId(1), "new note".to_string());
        assert_eq!(
            s.annotations.get_or_want(ItemId(1)),
            None,
            "an edit drops the cached note"
        );
        refill(&s);
        assert_eq!(
            s.annotations.get_or_want(ItemId(1)),
            Some(Some("new note".to_string()))
        );
        s.undo_last_edit();
        assert_eq!(
            s.annotations.get_or_want(ItemId(1)),
            None,
            "undo must not leave the undone note on the tile"
        );
        refill(&s);
        assert_eq!(s.annotations.get_or_want(ItemId(1)), Some(None));
        s.redo_last_edit();
        assert_eq!(
            s.annotations.get_or_want(ItemId(1)),
            None,
            "redo drops the cached (empty) note too"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn undo_and_redo_round_trip_every_kind_of_desktop_edit() {
        let (mut s, dir) = live("undo-kinds");
        s.select_single(ItemId(1));

        // Rating.
        s.apply_item_rating(ItemId(1), 4);
        assert_eq!(edit_state(&s, 1).rating, 4);
        assert_eq!(s.item_by_id(ItemId(1)).map(|r| r.rating), Some(4));
        assert!(s.undo_last_edit());
        assert_eq!(edit_state(&s, 1).rating, 0);
        assert_eq!(
            s.item_by_id(ItemId(1)).map(|r| r.rating),
            Some(0),
            "the resident row follows"
        );
        assert_eq!(s.status_toast.as_deref(), Some("Undid: Rating"));
        assert!(s.redo_last_edit());
        assert_eq!(edit_state(&s, 1).rating, 4);
        assert_eq!(
            s.selected_item_detail.as_ref().map(|d| d.rating),
            Some(4),
            "the inspector follows"
        );
        assert_eq!(s.status_toast.as_deref(), Some("Redid: Rating"));

        // Favourite and seen.
        s.apply_item_favourite(ItemId(1), true);
        s.apply_item_seen(ItemId(1), true);
        assert!(edit_state(&s, 1).favourite && edit_state(&s, 1).seen);
        s.undo_last_edit();
        assert!(!edit_state(&s, 1).seen && edit_state(&s, 1).favourite);
        s.undo_last_edit();
        assert!(!edit_state(&s, 1).favourite);
        s.redo_last_edit();
        s.redo_last_edit();
        assert!(edit_state(&s, 1).favourite && edit_state(&s, 1).seen);

        // Rename, note, URL (with the inspector fields following).
        s.apply_item_rename(ItemId(1), "Renamed".to_string());
        s.apply_item_annotation(ItemId(1), "a note".to_string());
        s.apply_item_url(ItemId(1), "https://example.com/x".to_string());
        let now = edit_state(&s, 1);
        assert_eq!(
            (
                now.name.as_str(),
                now.annotation.as_deref(),
                now.url.as_deref()
            ),
            ("Renamed", Some("a note"), Some("https://example.com/x"))
        );
        s.undo_last_edit();
        s.undo_last_edit();
        s.undo_last_edit();
        let back = edit_state(&s, 1);
        assert_eq!(
            (back.name.as_str(), back.annotation, back.url),
            ("item1", None, None)
        );
        assert_eq!(s.inspector_note_input, "", "the note field follows an undo");
        assert_eq!(
            s.item_by_id(ItemId(1)).map(|r| r.name.clone()),
            Some("item1".to_string())
        );
        s.redo_last_edit();
        assert_eq!(edit_state(&s, 1).name, "Renamed");
        assert_eq!(s.inspector_name_input, "Renamed");

        // Tags: add (creating the tag), remove, with Untagged counts following.
        s.apply_item_add_tag(ItemId(2), "maid");
        let tag = s.tag_id_by_name("maid").expect("tag in the catalog");
        assert!(lib(&s).items_with_tag(&ids(&[2]), tag).contains(&ItemId(2)));
        s.undo_last_edit();
        assert!(lib(&s).items_with_tag(&ids(&[2]), tag).is_empty());
        s.redo_last_edit();
        assert!(!lib(&s).items_with_tag(&ids(&[2]), tag).is_empty());
        s.select_single(ItemId(2));
        s.apply_item_remove_tag(ItemId(2), tag);
        assert!(lib(&s).items_with_tag(&ids(&[2]), tag).is_empty());
        s.undo_last_edit();
        assert!(!lib(&s).items_with_tag(&ids(&[2]), tag).is_empty());

        // Folder membership and folder rename.
        assert!(s.assign_items_to_folder(&ids(&[5]), FolderId(8), None));
        assert!(
            lib(&s)
                .items_in_folder(&ids(&[5]), FolderId(8))
                .contains(&ItemId(5))
        );
        s.undo_last_edit();
        assert!(lib(&s).items_in_folder(&ids(&[5]), FolderId(8)).is_empty());
        s.redo_last_edit();
        assert!(!lib(&s).items_in_folder(&ids(&[5]), FolderId(8)).is_empty());
        assert!(s.rename_folder_recorded(FolderId(8), "Sibling One"));
        assert_eq!(
            s.folder(FolderId(8)).map(|f| f.name.as_str()),
            Some("Sibling One")
        );
        s.undo_last_edit();
        assert_eq!(s.folder(FolderId(8)).map(|f| f.name.as_str()), Some("Sib1"));
        s.redo_last_edit();
        assert_eq!(
            lib(&s).folder_path_label(FolderId(8)),
            "Root / A / Sibling One"
        );

        // Trash and restore.
        s.apply_item_trash(ItemId(3));
        assert_eq!(lib(&s).trashed_ids(), ids(&[3]));
        assert!(!s.store.contains(ItemId(3)), "the item left the list");
        s.undo_last_edit();
        assert!(lib(&s).trashed_ids().is_empty());
        assert!(
            s.store.contains(ItemId(3)),
            "undo brings the row back into the list"
        );
        s.redo_last_edit();
        assert_eq!(lib(&s).trashed_ids(), ids(&[3]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn batch_edits_are_one_undo_step_that_restores_every_items_own_value() {
        let (mut s, dir) = live("undo-batch");
        for (id, rating) in [(1, 1), (2, 2), (3, 3)] {
            s.apply_item_rating(ItemId(id), rating);
        }
        s.undo.clear();
        let all = ids(&[1, 2, 3, 4]);
        s.apply_items_rating(&all, 5);
        assert_eq!(s.undo.undo_len(), 1, "one step for the whole batch");
        assert!(all.iter().all(|id| edit_state(&s, id.0).rating == 5));
        s.undo_last_edit();
        let restored: Vec<u8> = all.iter().map(|id| edit_state(&s, id.0).rating).collect();
        assert_eq!(
            restored,
            vec![1, 2, 3, 0],
            "each item gets its own previous rating back"
        );

        // "Mark all seen" is one batch, not N edits.
        s.undo.clear();
        s.apply_items_seen(&all, true);
        assert_eq!(s.undo.undo_len(), 1);
        s.undo_last_edit();
        assert!(all.iter().all(|id| !edit_state(&s, id.0).seen));

        // Batch tag: items that already had it are untouched by Undo.
        s.apply_items_add_tag(&ids(&[1]), "cat");
        s.undo.clear();
        let tag = s.tag_id_by_name("cat").unwrap();
        s.apply_items_add_tag(&all, "cat");
        s.undo_last_edit();
        assert_eq!(
            lib(&s).items_with_tag(&all, tag),
            ids(&[1]).into_iter().collect(),
            "item 1 keeps the tag it already had"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn history_is_bounded_a_new_edit_clears_redo_and_empty_stacks_say_so() {
        let (mut s, dir) = live("undo-bounds");
        assert!(!s.undo_last_edit());
        assert_eq!(s.status_toast.as_deref(), Some("Nothing to undo"));
        assert!(!s.redo_last_edit());
        assert_eq!(s.status_toast.as_deref(), Some("Nothing to redo"));
        for i in 0..130u32 {
            s.apply_item_rating(ItemId(1), (i % 5) as u8 + 1);
        }
        assert_eq!(s.undo.undo_len(), crate::undo::UNDO_CAP);
        s.undo_last_edit();
        assert!(s.undo.can_redo());
        s.apply_item_favourite(ItemId(2), true);
        assert!(!s.undo.can_redo(), "a fresh edit forgets the redo branch");

        // An edit that fails to persist records nothing and leaves the UI alone.
        let before = s.undo.undo_len();
        let rows_before = s.item_by_id(ItemId(1)).map(|r| r.rating);
        lib(&s).with_db_locked_for_test(|| {});
        s.live_library = Some(Arc::new(LiveLibrary::open(&lib(&s).db_path).unwrap()));
        {
            // Make the write fail: drop the table the edit needs.
            let l = lib(&s);
            let db = rusqlite::Connection::open(&l.db_path).unwrap();
            db.execute_batch("PRAGMA foreign_keys=OFF; ALTER TABLE items RENAME TO items_gone;")
                .unwrap();
        }
        s.apply_item_rating(ItemId(1), 5);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .starts_with("Could not save")
        );
        assert_eq!(s.undo.undo_len(), before);
        assert_eq!(s.item_by_id(ItemId(1)).map(|r| r.rating), rows_before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn batches_above_the_undo_limit_still_apply_but_are_not_recorded() {
        let (mut s, dir) = live("undo-limit");
        seed_many_items(&lib(&s), (UNDO_MAX_ITEMS + 500) as u32);
        let all: Vec<ItemId> = (1_000..1_000 + UNDO_MAX_ITEMS as u32 + 500)
            .map(ItemId)
            .collect();
        s.apply_items_favourite(&all, true);
        assert_eq!(s.undo.undo_len(), 0, "too large to snapshot first");
        assert!(
            edit_state(&s, 1_000).favourite
                && edit_state(&s, 1_000 + UNDO_MAX_ITEMS as u32).favourite
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trash_view_restores_selected_restores_all_and_empties_safely() {
        let (mut s, dir) = live("trash-view");
        // An Eagle original that must never be deleted.
        let eagle = dir.join("Seed.library/images/EAGLE00000004.info");
        std::fs::create_dir_all(&eagle).unwrap();
        std::fs::write(eagle.join("item4.png"), b"precious").unwrap();

        s.apply_items_trash(&ids(&[1, 2, 3, 4]));
        assert_eq!(
            (s.total_items, s.trash_count),
            (3, 4),
            "counters follow the trash"
        );
        crate::sidebar::open_trash(&mut s);
        assert!(s.trash_view);
        assert_eq!(
            s.matching_items(),
            4,
            "the Trash view lists the trashed items"
        );

        s.select_single(ItemId(2));
        s.restore_selected_from_trash();
        assert_eq!(lib(&s).trashed_ids(), ids(&[1, 3, 4]));
        assert_eq!(s.matching_items(), 3, "restored items leave the Trash view");
        assert_eq!(s.trash_count, 3);
        assert!(s.undo_last_edit(), "restoring is undoable");
        assert_eq!(lib(&s).trashed_ids(), ids(&[1, 2, 3, 4]));
        s.redo_last_edit();

        s.restore_all_from_trash();
        assert!(lib(&s).trashed_ids().is_empty());
        assert_eq!((s.trash_count, s.matching_items()), (0, 0));
        s.undo_last_edit();
        assert_eq!(
            lib(&s).trashed_ids(),
            ids(&[1, 3, 4]),
            "Restore All is one undo step"
        );

        // Delete inside the Trash never destroys; Empty Trash does, and clears history.
        s.empty_trash_now();
        assert!(lib(&s).trashed_ids().is_empty());
        assert_eq!(lib(&s).library_counts().total_items, 4);
        assert_eq!((s.trash_count, s.total_items), (0, 4));
        assert!(
            !s.undo.can_undo() && !s.undo.can_redo(),
            "nothing can be undone past Empty Trash"
        );
        assert!(
            eagle.join("item4.png").is_file(),
            "an Eagle library file survives Empty Trash"
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .starts_with("Emptied the Trash: 3 items deleted")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deleting_the_open_folder_navigates_up_and_cleans_history() {
        let (mut s, dir) = live("folder-delete-state");
        s.open_folder_generic(FolderId(2));
        s.open_folder_generic(FolderId(8));
        assert_eq!(s.active_folder, Some(FolderId(8)));
        assert!(
            s.nav_back
                .iter()
                .any(|n| n.active_folder == Some(FolderId(2)))
        );
        s.record_undo("x", Edit::Rating(vec![]), Edit::Rating(vec![]));

        assert!(s.delete_folder_now(FolderId(8), FolderDeleteMode::Reparent));
        assert!(s.folder(FolderId(8)).is_none());
        assert_eq!(
            s.active_folder,
            Some(FolderId(2)),
            "the view moves to the parent"
        );
        assert!(
            s.nav_back
                .iter()
                .all(|n| n.active_folder != Some(FolderId(8)))
        );
        assert_eq!(
            s.undo.next_undo_label(),
            Some("Delete folder"),
            "a folder delete is one Undo step on top of the older ones"
        );
        assert_eq!(s.undo.undo_len(), 2);
        assert_eq!(
            lib(&s).library_counts().total_items,
            7,
            "no item was deleted"
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .contains("stayed in the library")
        );

        // Reparent keeps the subtree's folders and counts consistent in memory.
        assert!(s.delete_folder_now(FolderId(2), FolderDeleteMode::Reparent));
        assert_eq!(
            s.folder(FolderId(3)).and_then(|f| f.parent_id),
            Some(FolderId(1))
        );
        assert_eq!(
            s.folder(FolderId(9)).and_then(|f| f.parent_id),
            Some(FolderId(1))
        );
        assert_eq!(
            s.folder_meta[&FolderId(1)].child_count,
            2,
            "Root now holds B and Sib2 (Sib1 was deleted)"
        );
        // Cascade removes the subtree.
        assert!(s.delete_folder_now(FolderId(3), FolderDeleteMode::Cascade));
        assert!(s.folder(FolderId(5)).is_none() && s.folder(FolderId(7)).is_none());
        assert_eq!(s.unsorted_count, lib(&s).library_counts().unsorted);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn moving_folders_and_quick_move_keep_counts_in_step() {
        let (mut s, dir) = live("quick-move");
        assert!(
            !s.move_folder_now(FolderId(2), Some(FolderId(7))),
            "no cycles"
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .contains("cannot move into itself")
        );
        assert!(s.move_folder_now(FolderId(9), Some(FolderId(8))));
        assert_eq!(
            s.folder(FolderId(9)).and_then(|f| f.parent_id),
            Some(FolderId(8))
        );
        assert!(s.sidebar_expanded.contains(&FolderId(8)));

        // Quick Move: add item 5 to Sib1 (item 5 lives in F).
        let before = s.folder(FolderId(8)).map_or(0, |f| f.item_count);
        assert!(s.assign_items_to_folder(&ids(&[5]), FolderId(8), None));
        assert_eq!(
            s.folder(FolderId(8)).map(|f| f.item_count),
            Some(before + 1)
        );
        assert_eq!(
            s.folder(FolderId(2)).map(|f| f.item_count),
            Some(
                lib(&s)
                    .bootstrap()
                    .unwrap()
                    .folders
                    .iter()
                    .find(|f| f.id == FolderId(2))
                    .unwrap()
                    .item_count
            ),
            "ancestors follow"
        );
        assert_eq!(s.status_toast.as_deref(), Some("Added 1 item to “Sib1”"));
        assert!(
            s.assign_items_to_folder(&ids(&[5]), FolderId(8), None),
            "idempotent"
        );
        assert_eq!(s.status_toast.as_deref(), Some("Already in “Sib1”"));

        // Move out of the open folder: item 6 from Sib1 into Root, one undo step.
        s.include_subfolders = false;
        s.open_folder_generic(FolderId(8));
        assert!(s.store.contains(ItemId(6)));
        assert!(s.assign_items_to_folder(&ids(&[6]), FolderId(1), Some(FolderId(8))));
        assert!(
            !s.store.contains(ItemId(6)),
            "the open folder's list refreshed"
        );
        assert_eq!(s.status_toast.as_deref(), Some("Moved 1 item to “Root”"));
        s.undo_last_edit();
        assert!(
            lib(&s)
                .items_in_folder(&ids(&[6]), FolderId(8))
                .contains(&ItemId(6))
        );
        assert!(lib(&s).items_in_folder(&ids(&[6]), FolderId(1)).is_empty());
        assert!(s.store.contains(ItemId(6)));
        // The in-memory counts match a fresh read of the database.
        let fresh = lib(&s).bootstrap().unwrap();
        for f in &fresh.folders {
            assert_eq!(
                s.folder(f.id).map(|m| m.item_count),
                Some(f.item_count),
                "folder {}",
                f.id.0
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_panicking_task_worker_still_frees_the_busy_flag() {
        let (mut s, dir) = live("task-guard");
        s.waker = Some(Arc::new(|| {}));
        s.task_busy = true;
        s.progress_banner = Some(("Importing…".to_string(), 0.0));
        let inbox = Arc::clone(&s.aux_inbox);
        let waker = s.waker.clone().unwrap();
        let _ = std::thread::spawn(move || {
            let _guard = TaskGuard::new(inbox, waker);
            panic!("worker died");
        })
        .join();
        drain_until(&mut s, |s| !s.task_busy);
        assert!(s.progress_banner.is_none());
        assert!(s.status_toast.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn adding_a_tag_in_another_case_reuses_the_existing_tag_and_undoes_cleanly() {
        let (mut s, dir) = live("tag-case");
        let mira = s.apply_items_add_tag(&ids(&[1]), "Mira").expect("tag");
        let before = s.tag_catalog.len();
        let again = s.apply_items_add_tag(&ids(&[2]), "mira").expect("tag");
        assert_eq!(again, mira, "\"mira\" attaches to the existing \"Mira\"");
        assert_eq!(s.tag_catalog.len(), before, "no case-variant tag appeared");
        let in_db = lib(&s).items_with_tag(&ids(&[1, 2]), mira);
        assert_eq!(in_db.len(), 2);
        // The database is clean too (not just the catalog): exactly one tag of that name.
        let variants = lib(&s)
            .bootstrap()
            .unwrap()
            .tag_catalog
            .values()
            .filter(|t| t.name.eq_ignore_ascii_case("mira"))
            .count();
        assert_eq!(variants, 1);

        assert!(s.undo_last_edit());
        let after_undo = lib(&s).items_with_tag(&ids(&[1, 2]), mira);
        assert!(after_undo.contains(&ItemId(1)) && !after_undo.contains(&ItemId(2)));
        assert_eq!(
            lib(&s)
                .bootstrap()
                .unwrap()
                .tag_catalog
                .values()
                .filter(|t| t.name.eq_ignore_ascii_case("mira"))
                .count(),
            1,
            "no stray tag after undo"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_edit_that_cannot_be_recorded_clears_the_undo_stack() {
        let (mut s, dir) = live("undo-unrecorded");
        s.apply_item_rating(ItemId(1), 3);
        assert!(s.undo.can_undo());
        s.apply_items_favourite(&[], true);
        assert!(
            s.undo.can_undo(),
            "an empty batch is a no-op, not an unrecorded edit"
        );
        // More items than an undo step may hold: applied, but unrecorded.
        let many: Vec<ItemId> = (1..=(UNDO_MAX_ITEMS as u32 + 1)).map(ItemId).collect();
        s.apply_items_seen(&many, true);
        assert!(
            !s.undo.can_undo(),
            "older steps must not partially revert across an unrecorded bulk edit"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tag_management_flows_through_state_and_drops_dead_filters() {
        let (mut s, dir) = live("tags-state");
        s.apply_items_add_tag(&ids(&[1, 2, 3]), "maid");
        s.apply_items_add_tag(&ids(&[3, 4]), "cat");
        let maid = s.tag_id_by_name("maid").unwrap();
        let cat = s.tag_id_by_name("cat").unwrap();

        assert!(s.rename_tag_now(maid, "Maid Cafe"));
        assert_eq!(s.tag_catalog[&maid].name, "Maid Cafe");
        assert_eq!(s.undo.next_undo_label(), Some("Rename tag"));
        assert!(
            !s.rename_tag_now(cat, "maid cafe"),
            "a taken name is refused"
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .contains("already exists")
        );

        s.filter.tags = vec![phoenix_core::TagPredicate::Has(maid)];
        assert!(s.merge_tag_now(maid, cat));
        assert!(!s.tag_catalog.contains_key(&maid) && s.tag_catalog.contains_key(&cat));
        assert!(
            s.filter.tags.is_empty(),
            "a merged-away tag stops filtering the grid"
        );
        assert_eq!(s.untagged_count, 3);

        s.filter.tags = vec![phoenix_core::TagPredicate::AnyOf(vec![cat])];
        assert!(s.set_tag_group_now(cat, "Animals", Some("#33AA55")));
        assert_eq!(s.tag_catalog[&cat].group, "Animals");
        assert!(s.delete_tag_now(cat));
        assert!(s.tag_catalog.is_empty() && s.filter.tags.is_empty());
        assert_eq!(s.untagged_count, 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A separate connection to the test library (another process's view of it).
    fn test_conn(s: &DesktopState) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(&lib(s).db_path).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        conn
    }

    fn folder_row(s: &DesktopState, id: u32) -> Option<(Option<u32>, String, i64)> {
        let db = test_conn(s);
        db.query_row(
            "SELECT parent_id, name, sort_order FROM folders WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    }

    fn folder_members(s: &DesktopState, id: u32) -> Vec<u32> {
        let db = test_conn(s);
        let mut stmt = db
            .prepare("SELECT item_id FROM item_folders WHERE folder_id = ?1 ORDER BY item_id")
            .unwrap();
        stmt.query_map([id], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn tagged(s: &DesktopState, tag: TagId) -> Vec<(u32, bool)> {
        let db = test_conn(s);
        let mut stmt = db
            .prepare("SELECT item_id, suggested FROM item_tags WHERE tag_id = ?1 ORDER BY item_id")
            .unwrap();
        stmt.query_map([tag.0], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn tags_text(s: &DesktopState, item: u32) -> String {
        test_conn(s)
            .query_row("SELECT tags_text FROM items WHERE id = ?1", [item], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn tag_rename_merge_and_delete_are_undoable_and_redoable() {
        let (mut s, dir) = live("undo-tags");
        s.apply_items_add_tag(&ids(&[1, 2, 3]), "maid");
        s.apply_items_add_tag(&ids(&[3, 4]), "cat");
        let maid = s.tag_id_by_name("maid").unwrap();
        let cat = s.tag_id_by_name("cat").unwrap();
        s.apply_item_rating(ItemId(1), 2);
        let older = s.undo.undo_len();

        // Rename.
        assert!(s.rename_tag_now(maid, "Maid Cafe"));
        assert_eq!(s.undo.undo_len(), older + 1, "older steps survive a rename");
        assert!(s.undo_last_edit());
        assert_eq!(s.tag_catalog[&maid].name, "maid");
        assert!(tags_text(&s, 1).contains("maid"));
        assert!(s.redo_last_edit());
        assert_eq!(s.tag_catalog[&maid].name, "Maid Cafe");
        assert!(s.undo_last_edit());

        // Merge: items 1, 2 gain `cat`, item 3 keeps its own `cat` row.
        assert!(s.merge_tag_now(maid, cat));
        assert_eq!(
            tagged(&s, cat),
            vec![(1, false), (2, false), (3, false), (4, false)]
        );
        assert!(s.undo_last_edit());
        assert_eq!(s.status_toast.as_deref(), Some("Undid: Merge tags"));
        assert_eq!(tagged(&s, maid), vec![(1, false), (2, false), (3, false)]);
        assert_eq!(tagged(&s, cat), vec![(3, false), (4, false)]);
        assert_eq!(s.tag_catalog[&maid].name, "maid");
        assert_eq!(tags_text(&s, 1), "maid");
        assert!(s.redo_last_edit());
        assert!(!s.tag_catalog.contains_key(&maid));
        assert_eq!(tagged(&s, cat).len(), 4);
        assert!(s.undo_last_edit(), "the redone merge is undoable again");
        assert_eq!(tagged(&s, maid).len(), 3);

        // Delete.
        assert!(s.delete_tag_now(cat));
        assert!(tagged(&s, cat).is_empty());
        assert!(s.undo_last_edit());
        assert_eq!(tagged(&s, cat), vec![(3, false), (4, false)]);
        assert_eq!(s.tag_catalog[&cat].name, "cat");
        assert_eq!(tags_text(&s, 3), "cat maid");
        assert!(s.redo_last_edit());
        assert!(!s.tag_catalog.contains_key(&cat));
        assert!(s.undo_last_edit());
        assert!(s.tag_catalog.contains_key(&cat));

        // The rating recorded before all of it is still the bottom-most step.
        while s.undo.undo_len() > older {
            assert!(s.undo_last_edit());
        }
        assert!(s.undo_last_edit());
        assert_eq!(edit_state(&s, 1).rating, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_move_and_delete_are_undoable_and_redoable() {
        let (mut s, dir) = live("undo-folders");
        let before_9 = folder_row(&s, 9).unwrap();
        assert!(s.move_folder_now(FolderId(9), Some(FolderId(8))));
        assert_eq!(folder_row(&s, 9).unwrap().0, Some(8));
        assert!(s.undo_last_edit());
        assert_eq!(
            folder_row(&s, 9).unwrap(),
            before_9,
            "parent and order come back"
        );
        assert_eq!(
            s.folder(FolderId(9)).and_then(|f| f.parent_id),
            Some(FolderId(2))
        );
        assert!(s.redo_last_edit());
        assert_eq!(folder_row(&s, 9).unwrap().0, Some(8));
        assert!(s.undo_last_edit());

        // Reparent delete: B (3) holds item 2 and has subfolder C (4).
        let before_4 = folder_row(&s, 4).unwrap();
        lib(&s)
            .set_folder_color(FolderId(3), Some("#336699".into()))
            .unwrap();
        assert!(s.delete_folder_now(FolderId(3), FolderDeleteMode::Reparent));
        assert!(folder_row(&s, 3).is_none());
        assert_eq!(folder_row(&s, 4).unwrap().0, Some(2), "C moved up");
        assert!(s.undo_last_edit());
        assert_eq!(folder_row(&s, 3).unwrap().1, "B");
        assert_eq!(folder_members(&s, 3), vec![2]);
        assert_eq!(folder_row(&s, 4).unwrap(), before_4, "C is back under B");
        assert_eq!(
            lib(&s)
                .folder_colors()
                .get(&FolderId(3))
                .map(String::as_str),
            Some("#336699")
        );
        assert!(
            s.folder(FolderId(3)).is_some(),
            "the sidebar shows it again"
        );
        assert!(s.redo_last_edit());
        assert!(folder_row(&s, 3).is_none());
        assert!(s.undo_last_edit());
        assert_eq!(folder_members(&s, 3), vec![2]);

        // Cascade delete: C (4) and its subtree D, E, F with items 3, 4 (in E) and 5 (in F).
        assert!(s.delete_folder_now(FolderId(4), FolderDeleteMode::Cascade));
        for id in 4..=7 {
            assert!(folder_row(&s, id).is_none());
        }
        assert!(s.undo_last_edit());
        assert_eq!(folder_row(&s, 7).unwrap().0, Some(6));
        assert_eq!(folder_members(&s, 6), vec![3, 4]);
        assert_eq!(folder_members(&s, 7), vec![5]);
        assert_eq!(
            lib(&s).library_counts().total_items,
            7,
            "no item was touched"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_import_is_undone_through_the_trash_and_redone() {
        let (mut s, dir) = live("undo-import");
        s.apply_item_rating(ItemId(1), 3);
        let src = dir.join("incoming").join("cute");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        write_png(&src.join("one.png"), 10);
        write_png(&src.join("sub").join("two.png"), 200);
        let folders_before = s.folders.len();
        s.import_paths(vec![src.clone()]);
        assert_eq!(s.total_items, 9);
        assert_eq!(s.folders.len(), folders_before + 2, "cute/ and cute/sub/");
        assert_eq!(s.undo.next_undo_label(), Some("Import 2 files"));
        let created: Vec<FolderId> = s
            .folders
            .iter()
            .filter(|f| f.name == "cute" || f.name == "sub")
            .map(|f| f.id)
            .collect();
        assert_eq!(created.len(), 2);

        assert!(s.undo_last_edit());
        assert_eq!(s.status_toast.as_deref(), Some("Undid: Import 2 files"));
        assert_eq!(
            lib(&s).trashed_ids().len(),
            2,
            "the imported items wait in the Trash"
        );
        assert_eq!(
            s.folders.len(),
            folders_before,
            "the empty folders it made are gone"
        );
        assert!(created.iter().all(|f| folder_row(&s, f.0).is_none()));
        assert_eq!(edit_state(&s, 1).rating, 3, "older steps are untouched");

        assert!(s.redo_last_edit());
        assert!(lib(&s).trashed_ids().is_empty());
        assert_eq!(s.folders.len(), folders_before + 2);
        let total: usize = created.iter().map(|f| folder_members(&s, f.0).len()).sum();
        assert_eq!(total, 2, "the items are filed back into their folders");

        // A folder the user put something else into since stays.
        let cute = *created
            .iter()
            .find(|f| s.folder(**f).is_some_and(|f| f.name == "cute"))
            .unwrap();
        // (Filed outside the history, as a sync or the daemon would.)
        lib(&s).add_items_to_folder(&ids(&[1]), cute).unwrap();
        assert!(s.undo_last_edit());
        assert!(
            folder_row(&s, cute.0).is_some(),
            "a folder with other items stays"
        );
        assert_eq!(lib(&s).trashed_ids().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_step_that_no_longer_fits_the_library_is_dropped_with_a_message() {
        let (mut s, dir) = live("undo-stale");
        s.apply_item_rating(ItemId(2), 4);
        s.apply_item_rename(ItemId(1), "Renamed".to_string());
        // Item 1 leaves the library behind the history's back (another process, a sync).
        test_conn(&s)
            .execute("DELETE FROM items WHERE id = 1", [])
            .unwrap();
        assert!(!s.undo_last_edit());
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.starts_with("Can't undo “Rename”")
                && toast.contains("no longer in the library")
                && toast.contains("the 1 older step below it"),
            "{toast}"
        );
        assert_eq!(
            s.undo.undo_len(),
            0,
            "the steps below it expected the name back first, so they go too"
        );
        assert!(!s.undo.can_redo());
        assert_eq!(edit_state(&s, 2).rating, 4, "nothing ran");

        // A tag deleted since its rename was recorded.
        s.apply_items_add_tag(&ids(&[3]), "maid");
        let maid = s.tag_id_by_name("maid").unwrap();
        assert!(s.rename_tag_now(maid, "Maid"));
        lib(&s).delete_tag(maid).unwrap();
        assert!(!s.undo_last_edit());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("the tag it changed no longer exists")
        );

        // A restore whose folder id was reused since.
        assert!(s.delete_folder_now(FolderId(9), FolderDeleteMode::Reparent));
        test_conn(&s)
            .execute("INSERT INTO folders (id, name) VALUES (9, 'Squatter')", [])
            .unwrap();
        assert!(!s.undo_last_edit());
        assert_eq!(
            folder_row(&s, 9).unwrap().1,
            "Squatter",
            "nothing was overwritten"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tag_id_reused_after_a_delete_never_receives_an_older_step() {
        let (mut s, dir) = live("undo-reused-tag");
        s.apply_items_add_tag(&ids(&[1]), "cat");
        let cat = s.tag_id_by_name("cat").unwrap();
        assert!(s.rename_tag_now(cat, "Cat"));
        assert!(s.delete_tag_now(cat));
        s.apply_items_add_tag(&ids(&[2]), "dog");
        let dog = s.tag_id_by_name("dog").unwrap();
        assert_eq!(dog, cat, "SQLite hands the freed id to the new tag");

        assert!(s.undo_last_edit(), "item 2 loses dog");
        assert!(!s.undo_last_edit(), "the delete cannot put cat back");
        let toast = s.status_toast.clone().unwrap();
        assert!(toast.starts_with("Can't undo “Delete tag”"), "{toast}");
        assert!(!s.undo.can_undo(), "the rename below it went too");
        assert!(!s.undo_last_edit());
        assert_eq!(
            test_conn(&s)
                .query_row("SELECT name FROM tags WHERE id = ?1", [dog.0], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            "dog",
            "the new tag was never renamed"
        );

        // A step whose tag id now names another tag, with nothing in between to catch it.
        s.apply_items_add_tag(&ids(&[3]), "maid");
        let maid = s.tag_id_by_name("maid").unwrap();
        let other = test_conn(&s);
        other
            .execute("DELETE FROM item_tags WHERE tag_id = ?1", [maid.0])
            .unwrap();
        other
            .execute("UPDATE tags SET name = 'bunny' WHERE id = ?1", [maid.0])
            .unwrap();
        other
            .execute(
                "INSERT INTO item_tags (item_id, tag_id, source, updated_at_ms) VALUES (5, ?1, 'test', 1)",
                [maid.0],
            )
            .unwrap();
        assert!(!s.undo_last_edit());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("the tag “maid” is now “bunny”"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(tagged(&s, maid), vec![(5, false)], "untouched");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_id_reused_after_a_delete_never_receives_an_older_step() {
        let (mut s, dir) = live("undo-reused-folder");
        assert!(s.move_folder_now(FolderId(9), Some(FolderId(8))));
        assert!(s.delete_folder_now(FolderId(9), FolderDeleteMode::Reparent));
        // Another process makes a folder that gets id 9.
        test_conn(&s)
            .execute("INSERT INTO folders (id, name) VALUES (9, 'Fresh')", [])
            .unwrap();
        assert!(!s.undo_last_edit());
        assert!(!s.undo.can_undo(), "the move below the delete went too");
        assert_eq!(folder_row(&s, 9).unwrap().0, None, "Fresh was not moved");
        assert_eq!(folder_row(&s, 9).unwrap().1, "Fresh");

        // A move whose folder id now names another folder.
        let (mut s, dir2) = live("undo-replaced-folder");
        assert!(s.move_folder_now(FolderId(8), Some(FolderId(1))));
        let other = test_conn(&s);
        other
            .execute("DELETE FROM folders WHERE id = 8", [])
            .unwrap();
        other
            .execute(
                "INSERT INTO folders (id, parent_id, name) VALUES (8, 1, 'Fresh')",
                [],
            )
            .unwrap();
        assert!(!s.undo_last_edit());
        let toast = s.status_toast.clone().unwrap();
        assert!(toast.contains("was replaced by “Fresh”"), "{toast}");
        assert_eq!(folder_row(&s, 8).unwrap().0, Some(1), "Fresh stays put");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn a_structural_step_that_cannot_run_leaves_the_history_with_older_steps() {
        let (mut s, dir) = live("undo-structural-fail");
        // The old name of a renamed tag was taken by another process meanwhile.
        s.apply_items_add_tag(&ids(&[1]), "maid");
        let maid = s.tag_id_by_name("maid").unwrap();
        assert!(s.rename_tag_now(maid, "Maid Cafe"));
        test_conn(&s)
            .execute("INSERT INTO tags (name) VALUES ('MAID')", [])
            .unwrap();
        assert!(!s.undo_last_edit());
        let toast = s.status_toast.clone().unwrap();
        assert!(toast.contains("another tag is named “maid” now"), "{toast}");
        assert!(
            !s.undo.can_undo(),
            "not stuck on top, and the add below went too"
        );
        assert!(!s.undo_last_edit(), "a second try finds nothing");
        assert_eq!(s.tag_catalog[&maid].name, "Maid Cafe");

        // The old parent of a moved folder is now inside it.
        assert!(s.move_folder_now(FolderId(3), None));
        test_conn(&s)
            .execute("UPDATE folders SET parent_id = 4 WHERE id = 2", [])
            .unwrap();
        assert!(!s.undo_last_edit());
        let toast = s.status_toast.clone().unwrap();
        assert!(toast.contains("is now inside the moved folder"), "{toast}");
        assert!(!s.undo.can_undo());
        assert_eq!(folder_row(&s, 3).unwrap().0, None, "B stays where it is");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_step_that_fails_when_it_runs_stays_on_top_with_the_history() {
        let (mut s, dir) = live("undo-run-fail");
        for (id, rating) in [(1, 1), (2, 2), (3, 3), (4, 4)] {
            s.apply_item_rating(ItemId(id), rating);
        }

        // Read-Only Mode: nothing is taken off a stack, nothing is lost.
        s.prefs.read_only_mode = true;
        assert!(!s.undo_last_edit());
        assert_eq!(s.undo.undo_len(), 4);
        assert_eq!(edit_state(&s, 4).rating, 4);
        s.prefs.read_only_mode = false;
        assert!(s.undo_last_edit());
        s.prefs.read_only_mode = true;
        assert!(!s.redo_last_edit());
        assert_eq!((s.undo.undo_len(), s.undo.redo_len()), (3, 1));
        s.prefs.read_only_mode = false;
        assert!(s.redo_last_edit());

        // Another process holds the write lock: the step fails and stays on top.
        lib(&s).exec_sql_for_test("PRAGMA busy_timeout = 0;");
        lib(&s).set_writer_patience_ms_for_test(0);
        let other = test_conn(&s);
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!s.undo_last_edit());
        assert_eq!(s.undo.undo_len(), 4, "a busy library drops nothing");
        assert_eq!(edit_state(&s, 4).rating, 4);
        other.execute_batch("ROLLBACK").unwrap();
        assert!(
            s.undo_last_edit(),
            "the same step runs once the lock is gone"
        );
        assert_eq!(edit_state(&s, 4).rating, 0);
        assert_eq!(s.undo.undo_len(), 3);

        // A multi-part step that stops half way stays on top; running it again repeats the
        // part already done harmlessly (parts set values, they do not add to them).
        s.apply_items_add_tag(&ids(&[5]), "maid");
        let maid = s.tag_id_by_name("maid").unwrap();
        s.record_undo(
            "Action “Broken”",
            Edit::Many(vec![
                Edit::Rating(vec![(ItemId(2), 5)]),
                Edit::RenameTag(maid, "   ".to_string()),
            ]),
            Edit::Many(vec![Edit::Rating(vec![(ItemId(2), 2)])]),
        );
        let depth = s.undo.undo_len();
        assert!(!s.undo_last_edit());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("must not be empty"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(s.undo.undo_len(), depth, "kept on top, nothing below lost");
        assert_eq!(edit_state(&s, 2).rating, 5, "the first part was applied");
        assert!(!s.undo_last_edit());
        assert_eq!(
            edit_state(&s, 2).rating,
            5,
            "and applying it again changes nothing"
        );
        assert_eq!(s.tag_catalog[&maid].name, "maid");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_redo_of_an_import_that_stopped_half_way_completes_on_retry() {
        let (mut s, dir) = live("undo-import-retry");
        let src = dir.join("incoming").join("cute");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("one.png"), 10);
        let folders_before = s.folders.len();
        s.import_paths(vec![src]);
        assert!(s.undo_last_edit());
        assert_eq!(lib(&s).trashed_ids().len(), 1);
        assert_eq!(s.folders.len(), folders_before);

        // The redo's first part ran, then the run stopped (a lock): the step is back on top.
        let entry = s.undo.take_redo().unwrap();
        let Edit::RedoImport { items, folders } = &entry.redo else {
            panic!("{:?}", entry.redo)
        };
        assert_eq!(folders.len(), 1);
        assert!(s.exec_edit(&Edit::Restore(items.clone())));
        s.history_step_failed(entry, false, Some("the library is busy".to_string()));
        assert!(s.undo.can_redo());

        assert!(s.redo_last_edit(), "{:?}", s.status_toast);
        assert!(lib(&s).trashed_ids().is_empty(), "the items left the Trash");
        assert_eq!(s.folders.len(), folders_before + 1, "the folder is back");
        let cute = s.folders.iter().find(|f| f.name == "cute").unwrap().id;
        assert_eq!(folder_members(&s, cute.0).len(), 1);
        assert!(s.undo.can_undo(), "and the import is undoable again");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reused_item_id_with_another_eagle_id_is_flagged() {
        let (mut s, dir) = live("undo-item-reused");
        s.apply_item_rating(ItemId(1), 2);
        s.apply_item_rating(ItemId(3), 5);
        // Item 3 was deleted elsewhere and its id went to a new item.
        test_conn(&s)
            .execute(
                "UPDATE items SET eagle_id = 'SOMEONE-ELSE' WHERE id = 3",
                [],
            )
            .unwrap();
        assert!(!s.undo_last_edit());
        let toast = s.status_toast.clone().unwrap();
        assert!(toast.contains("was replaced by another item"), "{toast}");
        assert_eq!(edit_state(&s, 3).rating, 5, "the new item was not touched");
        assert!(!s.undo.can_undo());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn undo_waits_for_a_busy_action_worker() {
        let (mut s, dir) = live("undo-worker-busy");
        s.apply_item_rating(ItemId(1), 2);
        s.actions.running = false;
        s.actions.worker_in_flight = true;
        assert!(!s.undo_last_edit());
        assert!(!s.redo_last_edit());
        assert_eq!(s.undo.undo_len(), 1, "nothing was taken off the stack");
        assert_eq!(edit_state(&s, 1).rating, 2);
        s.actions.worker_in_flight = false;
        assert!(s.undo_last_edit());
        assert_eq!(edit_state(&s, 1).rating, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_that_gains_an_eagle_id_still_matches_its_steps() {
        let (mut s, dir) = live("undo-folder-eagle-id");
        assert!(s.move_folder_now(FolderId(9), Some(FolderId(8))));
        // A sync to Eagle gives the Suzaku folder an Eagle id.
        test_conn(&s)
            .execute("UPDATE folders SET eagle_id = 'EAGLE9' WHERE id = 9", [])
            .unwrap();
        assert!(s.undo_last_edit(), "{:?}", s.status_toast);
        assert_eq!(folder_row(&s, 9).unwrap().0, Some(2));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_item_deleted_elsewhere_does_not_cost_the_rest_of_a_restore() {
        let (mut s, dir) = live("undo-item-gone");
        s.apply_items_add_tag(&ids(&[1, 2]), "maid");
        let maid = s.tag_id_by_name("maid").unwrap();
        assert!(s.delete_tag_now(maid));
        test_conn(&s)
            .execute("DELETE FROM items WHERE id = 1", [])
            .unwrap();
        assert!(s.undo_last_edit(), "{:?}", s.status_toast);
        assert_eq!(
            tagged(&s, maid),
            vec![(2, false)],
            "back on the item still there"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn smart_folder_redo_preserves_rename_across_restart() {
        let (lib, dir) = seeded_library("smart-folder-rename-redo");
        let path = lib.db_path.clone();
        let boot = lib.bootstrap().unwrap();
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        assert!(s.save_current_filter_as_smart_folder("Picks"));
        let index = s.smart_folders.len() - 1;
        let id = s.smart_folders[index].id.clone();
        assert!(s.delete_smart_folder_recorded(&id));
        assert!(s.undo_last_edit());
        assert!(s.rename_smart_folder(&id, "Favorites"));
        assert!(s.redo_last_edit());
        assert!(!s.smart_folders.iter().any(|p| p.id == id));
        assert!(
            s.undo
                .journal()
                .unwrap()
                .flush(std::time::Duration::from_secs(30))
        );
        drop(s);

        let lib = LiveLibrary::open(&path).unwrap();
        let boot = lib.bootstrap().unwrap();
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        assert!(s.undo_last_edit());
        assert_eq!(s.smart_folders[index].id, id);
        assert_eq!(s.smart_folders[index].name, "Favorites");
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn smart_folder_history_survives_reopening_the_library() {
        let (lib, dir) = seeded_library("smart-folder-restart");
        let path = lib.db_path.clone();
        let boot = lib.bootstrap().unwrap();
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        s.filter.min_rating = Some(4);
        assert!(s.save_current_filter_as_smart_folder("Picks"));
        let id = s.smart_folders.last().unwrap().id.clone();
        s.filter.min_rating = Some(2);
        assert!(s.update_smart_folder_from_filter(&id));
        assert!(s.delete_smart_folder_recorded(&id));
        assert!(
            s.undo
                .journal()
                .unwrap()
                .flush(std::time::Duration::from_secs(30))
        );
        drop(s);

        let lib = LiveLibrary::open(&path).unwrap();
        let boot = lib.bootstrap().unwrap();
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        assert!(!s.smart_folders.iter().any(|p| p.id == id));
        assert!(s.undo_last_edit());
        let rating = |s: &DesktopState| {
            s.smart_folders
                .iter()
                .find(|p| p.id == id)
                .unwrap()
                .min_rating
        };
        assert_eq!(rating(&s), Some(2));
        assert!(s.undo_last_edit());
        assert_eq!(rating(&s), Some(4));
        assert!(s.redo_last_edit());
        assert_eq!(rating(&s), Some(2));
        assert!(s.redo_last_edit());
        assert!(!s.smart_folders.iter().any(|p| p.id == id));
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_history_survives_closing_and_reopening_the_library() {
        let (lib0, dir) = seeded_library("undo-restart");
        let db_path = lib0.db_path.clone();
        let boot = lib0.bootstrap().unwrap();
        let mut s = DesktopState::from_library(Arc::new(lib0), boot);
        s.refresh_live_query();
        s.apply_item_rating(ItemId(1), 4);
        s.apply_items_add_tag(&ids(&[2]), "maid");
        let maid = s.tag_id_by_name("maid").unwrap();
        assert!(s.rename_tag_now(maid, "Maid Cafe"));
        assert!(s.undo_last_edit(), "the rename becomes a redo step");
        assert!(
            s.undo
                .journal()
                .unwrap()
                .flush(std::time::Duration::from_secs(30))
        );
        drop(s);

        let lib1 = LiveLibrary::open(&db_path).unwrap();
        let boot = lib1.bootstrap().unwrap();
        let mut s = DesktopState::from_library(Arc::new(lib1), boot);
        s.refresh_live_query();
        assert_eq!(s.undo.undo_len(), 2, "rating + add tag");
        assert_eq!(s.undo.redo_len(), 1, "the undone rename");
        assert!(s.redo_last_edit());
        assert_eq!(s.tag_catalog[&maid].name, "Maid Cafe");
        assert!(s.undo_last_edit());
        assert!(s.undo_last_edit(), "the tag goes");
        assert!(s.undo_last_edit());
        assert_eq!(edit_state(&s, 1).rating, 0);
        assert!(!s.undo.can_undo());
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_png(path: &std::path::Path, shade: u8) {
        let mut img = image::RgbImage::new(6, 4);
        for px in img.pixels_mut() {
            *px = image::Rgb([shade, 40, 90]);
        }
        img.save(path).unwrap();
    }

    /// A clipboard image as the OS hands it over: PNG bytes of a solid 6×4 image.
    fn clipboard_image(shade: u8) -> rune::clipboard::ClipboardImage {
        let mut bytes = Vec::new();
        image::RgbaImage::from_pixel(6, 4, image::Rgba([shade, 60, 120, 255]))
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        rune::clipboard::ClipboardImage::from_png(bytes).unwrap()
    }

    #[test]
    fn a_pasted_image_files_into_the_open_folder_and_is_deduplicated() {
        let (mut s, _dir) = live("paste-image");
        s.open_folder_generic(FolderId(8));
        let before = s.total_items;
        let count = s.folder(FolderId(8)).map(|f| f.item_count).unwrap();
        let content = rune::ClipboardContent::default().with_image(clipboard_image(10));
        assert!(s.paste_import(&content));
        assert!(!s.task_busy && s.progress_banner.is_none());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Imported 1 file"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(s.total_items, before + 1);
        assert_eq!(
            s.folder(FolderId(8)).map(|f| f.item_count),
            Some(count + 1),
            "filed into the open folder"
        );
        let names: Vec<String> = (0..s.store.len())
            .filter_map(|i| s.store.get(i).map(|item| item.name.to_string()))
            .collect();
        assert!(
            names.iter().any(|n| n.starts_with("Pasted image ")),
            "{names:?}"
        );

        // The same pixels again: BLAKE3 finds the existing item, nothing new is stored.
        assert!(s.paste_import(&content));
        assert_eq!(s.status_toast.as_deref(), Some("1 already in the library"));
        assert_eq!(s.total_items, before + 1);
    }

    #[test]
    fn pasted_files_and_urls_win_over_the_clipboard_image() {
        let (mut s, dir) = live("paste-image-files");
        let before = s.total_items;
        let file = dir.join("copied.png");
        write_png(&file, 77);
        // A file manager's copy: the file plus a preview bitmap of it.
        let content = rune::ClipboardContent::default()
            .with_files([file])
            .with_image(clipboard_image(200));
        assert!(s.paste_import(&content));
        assert_eq!(s.total_items, before + 1, "the file only, not its preview");
        let names: Vec<String> = (0..s.store.len())
            .filter_map(|i| s.store.get(i).map(|item| item.name.to_string()))
            .collect();
        assert!(names.iter().any(|n| n.starts_with("copied")), "{names:?}");
        assert!(!names.iter().any(|n| n.starts_with("Pasted image ")));
    }

    #[test]
    fn a_pasted_image_waits_for_nothing_and_writes_nothing_while_an_action_runs() {
        let (mut s, _dir) = live("paste-image-action");
        let before = s.total_items;
        s.actions.worker_in_flight = true;
        assert!(s.paste_import(&rune::ClipboardContent::default().with_image(clipboard_image(5))));
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.contains("paste the image again")),
            "{:?}",
            s.status_toast
        );
        assert_eq!(s.total_items, before);
        assert!(!s.task_busy);
    }

    #[test]
    fn the_temp_copy_of_a_pasted_image_is_removed_whatever_the_outcome() {
        let (s, dir) = live("paste-image-temp");
        let lib = s.live_library.clone().unwrap();
        let temp = dir.join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        let empty = |temp: &std::path::Path| std::fs::read_dir(temp).unwrap().next().is_none();

        let png = clipboard_image(42);
        let report = import_png_via_temp(&lib, &temp, "Pasted image.png", png.png(), None);
        assert_eq!(report.imported.len(), 1, "{report:?}");
        assert!(empty(&temp), "removed after a successful import");

        // An import failure (an empty file) still cleans up.
        let report = import_png_via_temp(&lib, &temp, "Pasted image.png", &[], None);
        assert_eq!(report.imported.len(), 0);
        assert!(
            report.failed[0].1.contains("the file is empty"),
            "{report:?}"
        );
        assert!(empty(&temp), "removed after a failed import");

        // A temp root that cannot take the folder reports instead of panicking.
        let report = import_png_via_temp(&lib, &dir.join("missing/x"), "a.png", png.png(), None);
        assert!(
            report.failed[0]
                .1
                .starts_with("cannot write the pasted image"),
            "{report:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_pasted_image_is_written_where_only_its_owner_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let temp = std::env::temp_dir();
        let (dir, path) = write_private_temp_image(&temp, "Pasted image.png", b"png").unwrap();
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
        assert!(
            dir.path()
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("suzaku-clipboard-"))
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"png");
        let kept = dir.path().to_path_buf();
        drop(dir);
        assert!(!kept.exists(), "dropping the handle removes the folder");
    }

    #[test]
    fn pasted_images_get_a_dated_name_valid_on_every_platform() {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 12, 18)
            .unwrap()
            .and_hms_opt(14, 3, 22)
            .unwrap();
        let name = clipboard_image_name(at);
        assert_eq!(name, "Pasted image 2026-12-18 at 14.03.22.png");
        assert_eq!(
            crate::library::sanitize_filename(&name).as_deref(),
            Some(name.as_str())
        );
    }

    #[test]
    fn image_export_uses_saved_edits_and_rejects_uploads() {
        let (mut s, dir) = live("image-export");
        let source = dir.join("incoming.png");
        write_png(&source, 22);
        let library = s.live_library.clone().unwrap();
        let id = library.import_files(&[source], None, |_, _| {}).imported[0];
        library
            .set_item_edit(
                id,
                Some(phoenix_core::ItemEdit {
                    turns: 1,
                    ..Default::default()
                }),
            )
            .unwrap();
        s.select_single(id);
        let kind = ExportKind::Images(image_export::Options {
            format: Some(crate::edit_render::OutFormat::Jpeg),
            max_edge: Some(3),
            remove_location: true,
            ..Default::default()
        });
        let out = dir.join("copies");
        s.run_export(kind, out.clone());
        assert_eq!(
            image::image_dimensions(out.join("incoming.jpg")).unwrap(),
            (2, 3)
        );
        let forbidden = library.uploads_dir().join("unsafe");
        s.run_export(kind, forbidden.clone());
        assert!(!forbidden.exists());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("Could not export images")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_and_export_run_inline_without_a_window_and_report_clearly() {
        let (mut s, dir) = live("import-state");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("one.png"), 10);
        write_png(&src.join("two.png"), 200);
        std::fs::write(src.join("empty.bin"), b"").unwrap();

        s.open_folder_generic(FolderId(8));
        assert_eq!(
            s.import_target_folder(),
            Some(FolderId(8)),
            "imports file into the open folder"
        );
        s.import_paths(vec![
            src.join("one.png"),
            src.join("two.png"),
            src.join("empty.bin"),
        ]);
        assert!(!s.task_busy && s.progress_banner.is_none());
        assert_eq!(s.total_items, 9, "counters include the imports");
        assert_eq!(s.matching_items(), 3, "the open folder lists them");
        assert_eq!(s.folder(FolderId(8)).map(|f| f.item_count), Some(3));
        let toast = s.status_toast.clone().unwrap();
        assert!(toast.starts_with("Imported 2 files"), "{toast}");
        assert!(
            toast.contains("1 failed (empty.bin: the file is empty)"),
            "{toast}"
        );
        s.import_paths(vec![src.join("one.png")]);
        assert_eq!(s.status_toast.as_deref(), Some("1 already in the library"));
        assert_eq!(s.total_items, 9);

        // Export the folder's items three ways.
        s.select_all_items();
        let out = dir.join("export");
        s.run_export(ExportKind::Csv, out.join("items.csv"));
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Exported 3 items to")
        );
        let csv = std::fs::read_to_string(out.join("items.csv")).unwrap();
        assert_eq!(csv.lines().count(), 4, "header + 3 rows");
        s.run_export(ExportKind::Markdown, out.join("items.md"));
        assert!(
            std::fs::read_to_string(out.join("items.md"))
                .unwrap()
                .contains("## one.png")
        );
        s.run_export(ExportKind::Files, out.join("files"));
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Exported 2 files to"),
            "{:?}",
            s.status_toast
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("1 missing or unverified")
        );
        assert!(out.join("files/one.png").is_file());

        // As an Eagle library: a new `Suzaku Export.library` inside the picked folder.
        s.run_export(ExportKind::EagleLibrary, out.clone());
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.starts_with("Exported 3 items as a .library folder to"),
            "{toast}"
        );
        assert!(toast.contains("1 missing or unverified"), "{toast}");
        let library = out.join("Suzaku Export.library");
        assert!(library.join("metadata.json").is_file());
        assert_eq!(
            std::fs::read_dir(library.join("images")).unwrap().count(),
            3
        );
        s.run_export(ExportKind::EagleLibrary, out.clone());
        assert!(
            out.join("Suzaku Export (2).library/metadata.json")
                .is_file()
        );

        // No dialog available: the export lands in <data_dir>/exports and says so.
        s.export_without_dialog(ExportKind::Csv);
        let exports = lib(&s).db_path.parent().unwrap().join("exports");
        assert_eq!(std::fs::read_dir(exports).unwrap().count(), 1);
        s.export_without_dialog(ExportKind::EagleLibrary);
        let exports = lib(&s).db_path.parent().unwrap().join("exports");
        assert_eq!(std::fs::read_dir(&exports).unwrap().count(), 2);
        assert!(
            std::fs::read_dir(&exports)
                .unwrap()
                .flatten()
                .any(|e| e.path().join("metadata.json").is_file()),
            "the fallback Eagle export is a .library folder"
        );
        s.clear_selection();
        s.run_export(ExportKind::Csv, out.join("none.csv"));
        assert_eq!(s.status_toast.as_deref(), Some("Select items to export"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn typing_dsl_operators_in_the_search_box_filters_the_grid() {
        let (mut s, dir) = live("search-box-dsl");
        assert_eq!(s.matching_items(), 7);
        let search = |s: &mut DesktopState, q: &str| {
            s.search_query = q.to_string();
            s.refresh_live_query();
            s.matching_items()
        };
        assert_eq!(search(&mut s, "ext:png"), 2);
        assert_eq!(search(&mut s, "ext:JPG kind:image"), 2);
        assert_eq!(search(&mut s, "kind:video"), 1);
        // `-ext:` is no operator: it stays free text, which no item contains.
        assert_eq!(search(&mut s, "kind:video -ext:mp4"), 0);
        assert_eq!(search(&mut s, "rating:>=1"), 0);
        assert_eq!(search(&mut s, "is:unseen ext:png item3"), 1);
        assert_eq!(search(&mut s, "folder:e"), 3);
        assert_eq!(search(&mut s, ""), 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn eagle_export_destination_is_a_fresh_library_folder() {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-eagle-dest-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            eagle_library_destination(&dir.join("Mine.LIBRARY")),
            dir.join("Mine.LIBRARY"),
            "a picked .library folder is used as is"
        );
        assert_eq!(
            eagle_library_destination(&dir),
            dir.join("Suzaku Export.library")
        );
        std::fs::create_dir_all(dir.join("Suzaku Export.library")).unwrap();
        assert_eq!(
            eagle_library_destination(&dir),
            dir.join("Suzaku Export (2).library")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn drain_until(s: &mut DesktopState, mut done: impl FnMut(&DesktopState) -> bool) {
        // Generous: only a real hang should trip it, not a starved worker on a loaded machine.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !done(s) {
            s.drain_aux();
            s.drain_live_query();
            s.drain_hydration();
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting on the worker"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn empty_trash_runs_off_the_ui_thread_and_refuses_a_second_run() {
        let (mut s, dir) = live("empty-trash-async");
        s.apply_items_trash(&[ItemId(1), ItemId(2)]);
        s.waker = Some(Arc::new(|| {}));
        s.empty_trash_now();
        assert!(
            s.trash_emptying,
            "the delete is on its worker, not on this thread"
        );
        s.empty_trash_now();
        assert_eq!(
            s.status_toast.as_deref(),
            Some("The Trash is already being emptied")
        );
        drain_until(&mut s, |s| !s.trash_emptying);
        assert!(lib(&s).trashed_ids().is_empty());
        drain_until(&mut s, |s| s.trash_count == 0);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .starts_with("Emptied the Trash: 2 items deleted"),
            "{:?}",
            s.status_toast
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_trash_waits_for_a_concurrent_write_commit_instead_of_failing() {
        let (mut s, dir) = live("empty-trash-busy");
        s.apply_items_trash(&[ItemId(1), ItemId(2)]);
        let library = lib(&s);
        // No SQLite-level wait: only Empty Trash's own retry can get past the other writer.
        library.exec_sql_for_test("PRAGMA busy_timeout = 0;");
        let other = rusqlite::Connection::open(&library.db_path).expect("second connection");
        other
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold the write lock");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            other.execute_batch("COMMIT;").expect("release");
        });
        s.empty_trash_now();
        releaser.join().unwrap();
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .starts_with("Emptied the Trash: 2 items deleted"),
            "{:?}",
            s.status_toast
        );
        assert!(library.trashed_ids().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_trash_dialog_states_the_real_counts_read_off_thread() {
        let (mut s, dir) = live("empty-trash-plan");
        s.apply_items_trash(&[ItemId(1), ItemId(2)]);
        // Item 3 stands for Eagle's own trash: Eagle origin, no user edit of the trash state.
        lib(&s).exec_sql_for_test(
            "UPDATE items SET trashed_at_ms = 5,
                    eagle_extra_json = '{\"lastModified\":9}' WHERE id = 3;
             UPDATE items SET suzaku_edited = 0 WHERE id = 3;",
        );
        s.waker = Some(Arc::new(|| {}));
        s.open_dialog(crate::dialogs::Dialog::EmptyTrash);
        assert!(s.trash_plan.is_none(), "not read on the UI thread");
        drain_until(&mut s, |s| s.trash_plan.is_some());
        let plan = s.trash_plan.clone().unwrap();
        assert_eq!((plan.purge, plan.kept), (2, 1));
        let text = crate::dialogs::empty_trash_message_for_test(&s);
        assert!(text.contains("delete 2 items"), "{text}");
        assert!(text.contains("1 item stays in the Trash"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn imports_run_off_thread_with_progress_and_refuse_a_second_task() {
        let (mut s, dir) = live("import-async");
        s.waker = Some(Arc::new(|| {}));
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        let files: Vec<PathBuf> = (0..30)
            .map(|i| {
                let p = src.join(format!("img{i}.png"));
                write_png(&p, i as u8 * 7);
                p
            })
            .collect();
        s.import_paths(files);
        assert!(s.task_busy, "the import runs on a worker");
        assert!(
            s.progress_banner
                .as_ref()
                .is_some_and(|(label, _)| label.starts_with("Importing"))
        );
        s.import_paths(vec![src.join("img0.png")]);
        assert_eq!(
            s.status_toast.as_deref(),
            Some("An import or export is still running")
        );
        drain_until(&mut s, |s| !s.task_busy);
        assert!(s.progress_banner.is_none());
        assert_eq!(s.status_toast.as_deref(), Some("Imported 30 files"));
        // The counters are re-read off-thread and land a moment later.
        drain_until(&mut s, |s| s.total_items == 37);
        drain_until(&mut s, |s| !s.loading_query);
        assert_eq!(s.matching_items(), 37);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn counters_refresh_off_thread_when_a_window_exists() {
        let (mut s, dir) = live("counts-async");
        s.waker = Some(Arc::new(|| {}));
        lib(&s).batch_move_to_trash(&ids(&[1, 2]), 5).unwrap();
        s.refresh_counts();
        drain_until(&mut s, |s| s.trash_count == 2);
        assert_eq!(s.total_items, 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn selection_ids_follow_list_order() {
        let (mut s, dir) = live("selection-order");
        s.sort_dir = SortDir::Desc;
        s.refresh_live_query();
        s.multi_selection = ids(&[2, 5, 1]).into_iter().collect();
        let order = s.selection_ids();
        let positions: Vec<usize> = order
            .iter()
            .map(|id| s.store.index_of(*id).unwrap())
            .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "{order:?} {positions:?}"
        );
        s.multi_selection.clear();
        s.selected_item = Some(ItemId(3));
        assert_eq!(s.selection_ids(), ids(&[3]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn undoing_a_restore_inside_the_trash_view_lists_the_items_again() {
        let (mut s, dir) = live("undo-trash-view");
        s.apply_items_trash(&ids(&[1, 2, 3]));
        crate::sidebar::open_trash(&mut s);
        assert_eq!(s.matching_items(), 3);
        s.select_single(ItemId(2));
        s.restore_selected_from_trash();
        assert_eq!(
            s.matching_items(),
            2,
            "the restored item leaves the Trash view"
        );
        assert!(s.undo_last_edit());
        assert_eq!(s.matching_items(), 3, "undoing the restore lists it again");
        assert!(s.store.contains(ItemId(2)));
        assert_eq!(s.trash_count, 3);
        assert!(s.redo_last_edit());
        assert_eq!(s.matching_items(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn edits_that_change_nothing_are_not_recorded() {
        let (mut s, dir) = live("undo-noop");
        s.apply_item_rating(ItemId(1), 3);
        let steps = s.undo.undo_len();
        s.apply_item_rating(ItemId(1), 3);
        s.apply_item_favourite(ItemId(2), false);
        s.apply_item_seen(ItemId(2), false);
        assert_eq!(
            s.undo.undo_len(),
            steps,
            "re-applying the same value adds no step"
        );
        s.apply_item_rename(ItemId(1), "item1".to_string());
        assert_eq!(
            s.undo.undo_len(),
            steps,
            "neither does a rename to the same name"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn adding_a_suggested_tag_by_hand_confirms_it_and_typing_never_resyncs_the_fields() {
        let (mut s, dir) = live("tag-confirm");
        s.select_single(ItemId(1));
        s.apply_item_add_tag(ItemId(1), "maid");
        let tag = s.tag_id_by_name("maid").unwrap();
        if let Some(t) = s
            .selected_item_detail
            .as_mut()
            .and_then(|item| item.tags.iter_mut().find(|t| t.tag_id == tag))
        {
            t.suggested = true;
        }
        s.apply_item_add_tag(ItemId(1), "maid");
        let confirmed = s
            .selected_item_detail
            .as_ref()
            .and_then(|d| d.tags.iter().find(|t| t.tag_id == tag))
            .map(|t| t.suggested);
        assert_eq!(
            confirmed,
            Some(false),
            "the old behaviour: a hand-typed tag is confirmed"
        );

        // Committing a note keeps the field the user is typing in untouched (caret stays put).
        s.inspector_note_edit = TextEdit::new("hello world");
        s.inspector_note_edit.set_caret(5);
        s.apply_item_annotation(ItemId(1), "hello world".to_string());
        assert_eq!(
            s.inspector_note_edit.focus, 5,
            "no resync on the user's own commit"
        );
        assert!(s.undo_last_edit());
        assert_eq!(s.inspector_note_input, "", "an undo does refresh the field");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_thumbnail_updates_non_previewable_item_and_preserves_adopted_original() {
        let (mut state, dir) = live("custom-thumb");
        let lib = state.live_library.clone().expect("live lib");

        // Create a non-previewable item whose original lives in the adopted Eagle library.
        let eagle_dir = dir.join("adopted.library");
        let eagle_info = eagle_dir.join("images").join("ARCH00000001.info");
        std::fs::create_dir_all(&eagle_info).unwrap();
        let eagle_orig = eagle_info.join("archive.zip");
        std::fs::write(&eagle_orig, b"PK\x03\x04dummy-zip").unwrap();

        let zip_id = ItemId(999);
        {
            let conn = rusqlite::Connection::open(dir.join("phoenix.db")).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [eagle_dir.to_string_lossy().as_ref()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms) \
                 VALUES (?1, 'ARCH00000001', 'archive', 'zip', 'other', 13, 0, 0, 1000, 1000)",
                [zip_id.0],
            )
            .unwrap();
        }
        // Re-open LiveLibrary with the library_root pointing at eagle_dir.
        let reopened = Arc::new(LiveLibrary::open(&dir.join("phoenix.db")).unwrap());
        state.live_library = Some(Arc::clone(&reopened));
        drop(lib);

        // Prepare a 16x16 PNG image to use as custom thumbnail.
        let cover_src = dir.join("cover.png");
        let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([220, 40, 80, 255]));
        img.save(&cover_src).unwrap();

        // Read-only mode blocks setting a custom thumbnail.
        state.prefs.read_only_mode = true;
        state.set_custom_thumbnail_from_path(zip_id, cover_src.clone());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Read-only")),
            "{:?}",
            state.status_toast
        );
        assert!(reopened.resolve_thumb_for_item(zip_id).is_none());

        // Turn off Read-Only Mode and set the custom thumbnail.
        state.prefs.read_only_mode = false;
        state.set_custom_thumbnail_from_path(zip_id, cover_src);

        let thumb = reopened
            .resolve_thumb_for_item(zip_id)
            .expect("custom thumbnail resolved");
        let canon_thumb = thumb.canonicalize().unwrap_or_else(|_| thumb.clone());
        let canon_uploads = reopened
            .uploads_dir()
            .canonicalize()
            .unwrap_or_else(|_| reopened.uploads_dir());
        assert!(
            canon_thumb.starts_with(&canon_uploads),
            "custom thumbnail lives in uploads, never Eagle dir: {canon_thumb:?} vs {canon_uploads:?}"
        );
        assert!(
            !eagle_info.join("archive_thumbnail.jpg").exists()
                && !eagle_info.join("archive_thumbnail.webp").exists(),
            "adopted Eagle library must never be modified"
        );
        // Original asset in the adopted Eagle library still resolves cleanly!
        let resolved_orig = reopened
            .resolve_original_asset_only_on_disk("ARCH00000001", "archive", "zip")
            .expect("original still resolves from Eagle dir");
        assert_eq!(resolved_orig, eagle_orig);

        let (item, _extra) = reopened.get_item_detail(zip_id).unwrap().unwrap();
        assert!(
            !item.palettes.is_empty(),
            "palette extracted from custom thumb"
        );
        assert!(item.modified_at_ms > 1000, "modified_at_ms bumped");
        let after_set_mod = item.modified_at_ms;

        // Read-only mode blocks resetting the thumbnail too.
        state.prefs.read_only_mode = true;
        state.reset_custom_thumbnail(zip_id);
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Read-only")),
            "{:?}",
            state.status_toast
        );
        assert!(reopened.resolve_thumb_for_item(zip_id).is_some());

        // Resetting restores the default (no thumbnail), clears custom palette & pHash,
        // prunes the empty uploads/<id>.info dir, and leaves the Eagle original untouched.
        state.prefs.read_only_mode = false;
        state.reset_custom_thumbnail(zip_id);
        assert!(
            reopened.resolve_thumb_for_item(zip_id).is_none(),
            "custom thumbnail cleared on reset"
        );
        assert!(
            !reopened.uploads_dir().join("ARCH00000001.info").exists(),
            "empty uploads/<id>.info removed after reset"
        );
        let (reset_item, _) = reopened.get_item_detail(zip_id).unwrap().unwrap();
        assert!(reset_item.palettes.is_empty(), "custom palette cleared");
        assert!(reset_item.phash.is_none(), "custom phash cleared");
        assert!(reset_item.modified_at_ms > after_set_mod);
        assert_eq!(
            reopened
                .resolve_original_asset_only_on_disk("ARCH00000001", "archive", "zip")
                .expect("original still resolves from Eagle dir"),
            eagle_orig
        );

        // Desktop Undo restores the custom thumbnail and its palette; Redo resets it again.
        assert!(state.undo_last_edit(), "undo reset thumbnail");
        assert!(
            reopened.resolve_thumb_for_item(zip_id).is_some(),
            "undo restored custom thumbnail"
        );
        let (undone_item, _) = reopened.get_item_detail(zip_id).unwrap().unwrap();
        assert!(
            !undone_item.palettes.is_empty(),
            "undo restored custom palette"
        );
        assert!(state.redo_last_edit(), "redo reset thumbnail");
        assert!(
            reopened.resolve_thumb_for_item(zip_id).is_none(),
            "redo cleared custom thumbnail again"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_thumbnail_oversized_sidecar_omits_destructive_undo_snapshot() {
        let (mut state, dir) = live("oversized-thumb-undo");
        let lib = state.live_library.clone().expect("live lib");

        let item_id = ItemId(1);
        let (eagle_id, name) = {
            let conn = rusqlite::Connection::open(dir.join("phoenix.db")).unwrap();
            conn.query_row("SELECT eagle_id, name FROM items WHERE id = 1", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
        };
        let info_dir = lib.uploads_dir().join(format!("{eagle_id}.info"));
        std::fs::create_dir_all(&info_dir).unwrap();
        // Plant an oversized (> 2 MiB) existing sidecar in uploads/<id>.info/.
        let huge_sidecar = info_dir.join(format!("{name}_thumbnail.png"));
        std::fs::write(
            &huge_sidecar,
            vec![0x11u8; crate::undo::MAX_UNDO_THUMB_BYTES + 128],
        )
        .unwrap();

        let cover_src = dir.join("small_cover.png");
        image::RgbaImage::from_pixel(12, 12, image::Rgba([200, 40, 40, 255]))
            .save(&cover_src)
            .unwrap();

        let undo_before_len = state.undo.undo_len();
        state.set_custom_thumbnail_from_path(item_id, cover_src);
        assert_eq!(
            state.undo.undo_len(),
            undo_before_len,
            "oversized prior sidecar must omit undo recording instead of storing a destructive None"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_thumbnail_respects_locked_folders_trash_view_and_undecodable_owned_images() {
        let (mut state, dir) = live("locked-thumb-guards");
        let lib = state.live_library.clone().expect("live lib");

        // Mark folder 10 as password-locked and file item 1 inside it.
        let vault_id = FolderId(10);
        let item_id = ItemId(1);
        {
            let conn = rusqlite::Connection::open(dir.join("phoenix.db")).unwrap();
            conn.execute(
                "INSERT INTO folders (id, eagle_id, name, modified_at_ms, sort_order, pinned, eagle_extra_json) \
                 VALUES (10, 'VAULT10', 'Vault', 1000, 0, 0, '{\"password\":\"deadbeef\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 10, 0)",
                [],
            )
            .unwrap();
        }
        state.folders.push(phoenix_core::Folder {
            id: vault_id,
            eagle_id: Some(phoenix_core::EagleId("VAULT10".into())),
            parent_id: None,
            name: "Vault".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 1000,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 1,
            eagle_extra_json: Some("{\"password\":\"deadbeef\"}".into()),
        });
        state.touch_folder_tree();

        let cover_src = dir.join("cover.png");
        image::RgbaImage::from_pixel(12, 12, image::Rgba([220, 40, 40, 255]))
            .save(&cover_src)
            .unwrap();

        // 1. Locked folder blocks set & reset thumbnail.
        state.set_custom_thumbnail_from_path(item_id, cover_src.clone());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Unlock")),
            "expected locked-folder toast, got {:?}",
            state.status_toast
        );
        assert!(lib.resolve_thumb_for_item(item_id).is_none());

        state.status_toast = None;
        state.reset_custom_thumbnail(item_id);
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Unlock")),
            "expected locked-folder toast on reset, got {:?}",
            state.status_toast
        );

        // 2. Unlock vault, set custom thumbnail, then re-lock vault: Undo must refuse while locked.
        let vault_fp = phoenix_core::folder_lock::VerifierFingerprint::from_verifier(
            &state
                .folder(vault_id)
                .and_then(|f| f.password_verifier())
                .expect("vault verifier"),
        );
        state.unlocked_folders.insert(vault_id, vault_fp);
        state.set_custom_thumbnail_from_path(item_id, cover_src.clone());
        let set_thumb = lib
            .resolve_thumb_for_item(item_id)
            .expect("thumbnail written while unlocked");
        assert!(set_thumb.is_file());
        assert!(state.undo.can_undo());

        state.unlocked_folders.remove(&vault_id);
        state.status_toast = None;
        assert!(
            !state.undo_last_edit(),
            "Undo of Edit::Thumbnail must be refused after re-locking the folder"
        );
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Unlock")),
            "expected locked-folder toast on Undo, got {:?}",
            state.status_toast
        );
        assert!(set_thumb.is_file(), "locked thumbnail remains untouched");
        assert!(
            state.undo.can_undo(),
            "refused Undo step stays on the undo stack until unlocked"
        );

        // 3. Re-unlocking allows Undo to proceed cleanly.
        state.unlocked_folders.insert(vault_id, vault_fp);
        assert!(state.undo_last_edit(), "Undo succeeds once unlocked");
        assert!(lib.resolve_thumb_for_item(item_id).is_none());

        // 4. Trash view blocks thumbnail set/reset (including via Command Palette).
        state.trash_view = true;
        state.selected_item = Some(item_id);
        state.set_custom_thumbnail_from_path(item_id, cover_src.clone());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Trash")),
            "expected Trash toast on set, got {:?}",
            state.status_toast
        );
        state.status_toast = None;
        crate::command_palette::apply_palette_action(
            &mut state,
            crate::command_palette::PaletteAction::ResetThumbnail,
        );
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Trash")),
            "expected Trash toast on palette reset, got {:?}",
            state.status_toast
        );

        // 5. Suzaku-owned image with undecodable original fails reset without deleting existing cover.
        state.trash_view = false;
        state.set_custom_thumbnail_from_path(item_id, cover_src);
        let existing_thumb = lib.resolve_thumb_for_item(item_id).expect("thumb exists");
        let (eagle_id, name, ext) = {
            let conn = rusqlite::Connection::open(dir.join("phoenix.db")).unwrap();
            conn.query_row(
                "SELECT eagle_id, name, ext FROM items WHERE id = 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap()
        };
        let orig_path = lib
            .uploads_dir()
            .join(format!("{eagle_id}.info"))
            .join(format!("{name}.{ext}"));
        std::fs::write(&orig_path, b"corrupt-image-bytes").unwrap();
        assert!(
            lib.reset_custom_thumbnail(item_id).is_err(),
            "undecodable Suzaku-owned image must error on reset"
        );
        assert!(
            existing_thumb.is_file(),
            "existing custom thumbnail must not be deleted when original image fails decode"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_custom_thumbnail_preserves_original_named_thumbnail_keeps_catalog_warm_and_sees_foreign_updates()
     {
        let dir =
            std::env::temp_dir().join(format!("suzaku-custom-thumb-safety-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms) \
                     VALUES (1, 'THMB00000001', 'foo_thumbnail', 'png', 'image', 100, 16, 16, 1000, 1000), \
                            (2, 'EXTRN0000002', 'external_doc', 'zip', 'other', 50, 0, 0, 1000, 1000)",
                    [],
                )
                .unwrap();
        }
        let uploads_info = dir.join("uploads").join("THMB00000001.info");
        std::fs::create_dir_all(&uploads_info).unwrap();
        let orig_path = uploads_info.join("foo_thumbnail.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([20, 40, 220, 255]))
            .save(&orig_path)
            .unwrap();
        let orig_bytes = std::fs::read(&orig_path).unwrap();

        let lib = LiveLibrary::open(&db_path).unwrap();
        // Install a warm FastCatalog so we can verify `set_custom_thumbnail_from_image` patches
        // it in place without dropping it to `None`.
        let cat = crate::fast_catalog::FastCatalog::build_from_conn(
            &rusqlite::Connection::open(&db_path).unwrap(),
        )
        .unwrap();
        lib.install_fresh_catalog_for_test(cat);
        assert!(lib.catalog_is_fresh(), "catalog starts warm and fresh");

        let red_cover = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([230, 30, 30]),
        ));
        let updated = lib
            .set_custom_thumbnail_from_image(ItemId(1), &red_cover)
            .expect("set custom thumbnail");
        assert!(
            orig_path.is_file(),
            "original foo_thumbnail.png must never be deleted"
        );
        assert_eq!(std::fs::read(&orig_path).unwrap(), orig_bytes);
        assert!(
            updated
                .new_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("THMB00000001_thumbnail.")),
            "fallback stem uses eagle_id: {:?}",
            updated.new_path
        );
        assert!(
            lib.catalog_is_fresh(),
            "catalog must remain warm and fresh after set_custom_thumbnail_from_image"
        );
        // Verify updated palette is immediately queryable in the warm FastCatalog.
        let color_q = crate::library::LiveQuery {
            color: Some(crate::state::ColorFilterBucket::Red),
            ..Default::default()
        };
        let snap = lib.query_snapshot_arc(&color_q, None).unwrap();
        assert_eq!(snap.ids.as_slice(), &[1]);

        // Resetting regenerates the blue default thumbnail from `foo_thumbnail.png` without
        // deleting `foo_thumbnail.png`, keeps FastCatalog warm and fresh, and restores Blue.
        let reset = lib
            .reset_custom_thumbnail(ItemId(1))
            .expect("reset custom thumbnail");
        assert!(
            orig_path.is_file(),
            "original foo_thumbnail.png must still exist after reset"
        );
        assert_eq!(std::fs::read(&orig_path).unwrap(), orig_bytes);
        assert!(
            lib.catalog_is_fresh(),
            "catalog must remain warm and fresh after reset_custom_thumbnail"
        );
        assert!(
            lib.query_snapshot_arc(&color_q, None)
                .unwrap()
                .ids
                .is_empty(),
            "red custom palette cleared from warm FastCatalog"
        );
        let blue_q = crate::library::LiveQuery {
            color: Some(crate::state::ColorFilterBucket::Blue),
            ..Default::default()
        };
        assert_eq!(
            lib.query_snapshot_arc(&blue_q, None)
                .unwrap()
                .ids
                .as_slice(),
            &[1]
        );
        let reset_thumb_path = reset.new_path.expect("regenerated thumbnail path");
        let reset_rgb = image::open(&reset_thumb_path).unwrap().to_rgb8();
        let px = reset_rgb.get_pixel(0, 0).0;
        assert!(
            px[2] > 180 && px[0] < 80,
            "expected regenerated blue thumbnail, got RGB {px:?}"
        );

        // Verify a foreign write (simulating `phoenixd` `POST /api/item/setThumbnail`) refreshes
        // `resolve_thumb_for_item` without restarting desktop.
        assert!(lib.resolve_thumb_for_item(ItemId(2)).is_none());
        let ext_dir = dir.join("uploads").join("EXTRN0000002.info");
        std::fs::create_dir_all(&ext_dir).unwrap();
        let ext_thumb = ext_dir.join("external_doc_thumbnail.jpg");
        red_cover.save(&ext_thumb).unwrap();
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute("UPDATE items SET modified_at_ms = 9999 WHERE id = 2", [])
                .unwrap();
        }
        let resolved = lib
            .resolve_thumb_for_item(ItemId(2))
            .expect("foreign custom thumbnail resolved without restart");
        assert_eq!(
            resolved.canonicalize().unwrap_or(resolved),
            ext_thumb.canonicalize().unwrap_or(ext_thumb)
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn foreign_same_path_thumbnail_overwrite_invalidates_cached_assets_after_resolved_thumbs_clear()
    {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-foreign-thumb-overwrite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms) \
                     VALUES (1, 'OVERWRT0001', 'cover_item', 'zip', 'other', 50, 0, 0, 1000, 1000)",
                    [],
                )
                .unwrap();
        }
        let thumb_dir = dir.join("uploads").join("OVERWRT0001.info");
        std::fs::create_dir_all(&thumb_dir).unwrap();
        let thumb_path = thumb_dir.join("cover_item_thumbnail.jpg");
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([20, 40, 220]),
        ))
        .save(&thumb_path)
        .unwrap();

        let lib = LiveLibrary::open(&db_path).unwrap();
        // Initial hydration populates `resolved_thumbs` and `thumb_modified_stamps` for ItemId(1).
        let first = lib.hydrate_ids(&[1]).unwrap();
        let cached_path = first
            .media_paths
            .get(&ItemId(1))
            .map(|(p, _)| p.clone())
            .expect("initial thumbnail resolved");
        // Populate an asset cache entry keyed by `cached_path`.
        assert!(crate::assets::compute_histogram(&cached_path).is_some());
        assert!(crate::assets::compute_histogram_cached(&cached_path).is_some());

        // Simulate a foreign `phoenixd` `POST /api/item/setThumbnail` overwriting the EXACT same
        // thumbnail path and bumping `modified_at_ms` in SQLite.
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([230, 30, 30]),
        ))
        .save(&thumb_path)
        .unwrap();
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute("UPDATE items SET modified_at_ms = 2000 WHERE id = 1", [])
                .unwrap();
        }

        // Trigger foreign-commit detection BEFORE `finish_rows`, clearing `resolved_thumbs` first.
        let _ = lib.resolve_thumb_for_item(ItemId(1));

        // Next `hydrate_ids` (`finish_rows`) sees `modified_at_ms` bumped and MUST still
        // invalidate the asset cache for `cached_path` even though `resolved_thumbs` was empty.
        let _ = lib.hydrate_ids(&[1]).unwrap();
        assert!(
            crate::assets::compute_histogram_cached(&cached_path).is_none(),
            "same-path foreign overwrite must invalidate cached asset entry"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// Wall-clock cost of the full `bootstrap()` that runs on the UI thread after import and
    /// folder / tag operations. Ignored by default (it seeds a large library); run with
    /// `cargo test -p phoenix-desktop --bin suzaku bootstrap_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "seeds a large library; prints timings"]
    fn bootstrap_timing_on_a_large_library() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-bootstrap-timing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");
        let (folders, items) = (54_625_u32, 1_500_000_u32);
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            let c = db.conn();
            c.execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {folders})
                 INSERT INTO folders (id, parent_id, name) SELECT i, CASE WHEN i <= 600 THEN NULL ELSE 1 + (i % 600) END, 'Folder ' || i FROM n;
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {items})
                 INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms, tags_text)
                 SELECT i, 'E' || i, 'item' || i, 'jpg', 'image', 100, 640, 480, i, i, CASE WHEN i % 3 = 0 THEN '' ELSE 'tag' END FROM n;
                 INSERT INTO item_folders (item_id, folder_id, position) SELECT id, 1 + (id % {folders}), id FROM items;"
            ))
            .unwrap();
        }
        let lib = LiveLibrary::open(&db_path).unwrap();
        let started = std::time::Instant::now();
        let boot = lib.bootstrap().unwrap();
        let bootstrap = started.elapsed();
        let started = std::time::Instant::now();
        let counts = lib.library_counts();
        let counts_time = started.elapsed();
        let direct: HashMap<u32, u32> = boot
            .folder_meta
            .iter()
            .map(|(id, m)| (id.0, m.direct_item_count))
            .collect();
        let started = std::time::Instant::now();
        let tree = lib.load_folder_tree(&direct).unwrap();
        let tree_time = started.elapsed();
        println!(
            "first-load bootstrap: {bootstrap:?} ({} folders, {} items); library_counts (async): {counts_time:?} ({counts:?}); reload_library_metadata tree load: {tree_time:?} ({} folders)",
            boot.folders.len(),
            boot.total_items,
            tree.folders.len()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn store_item_ids(s: &DesktopState) -> Vec<ItemId> {
        (0..s.store.len())
            .filter_map(|i| s.store.get(i).map(|row| row.id))
            .collect()
    }

    fn write_minimal_stored_zip(path: &std::path::Path, entry_name: &str, data: &[u8]) {
        let name = entry_name.as_bytes();
        let len = data.len() as u32;
        let name_len = name.len() as u16;
        // Minimal valid ZIP (stored, CRC32 = 0 is fine for path-traversal check before read).
        let mut buf = Vec::new();
        // Local file header
        buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        buf.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        buf.extend_from_slice(&0u16.to_le_bytes()); // time
        buf.extend_from_slice(&0u16.to_le_bytes()); // date
        buf.extend_from_slice(&0u32.to_le_bytes()); // crc32
        buf.extend_from_slice(&len.to_le_bytes()); // comp size
        buf.extend_from_slice(&len.to_le_bytes()); // uncomp size
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        buf.extend_from_slice(name);
        buf.extend_from_slice(data);
        let cd_offset = buf.len() as u32;
        // Central directory header
        buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        buf.extend_from_slice(&0u16.to_le_bytes()); // method
        buf.extend_from_slice(&0u16.to_le_bytes()); // time
        buf.extend_from_slice(&0u16.to_le_bytes()); // date
        buf.extend_from_slice(&0u32.to_le_bytes()); // crc32
        buf.extend_from_slice(&len.to_le_bytes()); // comp size
        buf.extend_from_slice(&len.to_le_bytes()); // uncomp size
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
        buf.extend_from_slice(&0u16.to_le_bytes()); // disk start
        buf.extend_from_slice(&0u16.to_le_bytes()); // int attrs
        buf.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
        buf.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        buf.extend_from_slice(name);
        let cd_size = (buf.len() as u32) - cd_offset;
        // End of central directory
        buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // disk num
        buf.extend_from_slice(&0u16.to_le_bytes()); // cd disk
        buf.extend_from_slice(&1u16.to_le_bytes()); // entries on disk
        buf.extend_from_slice(&1u16.to_le_bytes()); // total entries
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn tag_group_lifecycle_filtering_locked_folders_and_read_only_mode() {
        let (mut s, dir) = live("tag-group-lifecycle");
        let lib = s.live_library.clone().expect("live lib");

        // Create a tag group and assign two tags to it.
        assert!(s.create_tag_group_now("Style", Some("#3E63DD")));
        let style_id = s
            .tag_groups
            .iter()
            .find(|g| g.name == "Style")
            .expect("created group")
            .id;

        s.apply_items_add_tag(&ids(&[1]), "watercolor");
        s.apply_items_add_tag(&ids(&[2]), "oil");
        let t_water = s.tag_id_by_name("watercolor").expect("watercolor tag");
        let t_oil = s.tag_id_by_name("oil").expect("oil tag");
        assert!(s.set_tag_group_now(t_water, "Style", None));
        assert!(s.set_tag_group_now(t_oil, "Style", None));

        // Trash item 2 so non-trashed filtering is verified.
        s.apply_item_trash(ItemId(2));

        // Put item 3 in a password-protected locked folder and tag it with watercolor too.
        let vault_id = lib.create_folder("Vault", None).expect("vault folder").id;
        {
            let db = phoenix_db::PhoenixDb::open(&lib.db_path).unwrap();
            db.conn()
                .execute(
                    "UPDATE folders SET eagle_extra_json = ?1 WHERE id = ?2",
                    rusqlite::params![r#"{"password":"secret"}"#, vault_id.0],
                )
                .unwrap();
        }
        s.reload_library_metadata();
        assert!(s.is_folder_locked(vault_id));
        assert!(s.assign_items_to_folder(&ids(&[3]), vault_id, None));
        s.apply_items_add_tag(&ids(&[3]), "watercolor");

        // Filter by Tag Group: must include item 1, exclude trashed item 2 AND locked item 3!
        s.apply_tag_group_filter(style_id);
        assert_eq!(s.active_tag_group, Some(style_id));
        let shown = store_item_ids(&s);
        assert!(
            shown.contains(&ItemId(1)),
            "matching item 1 shown: {shown:?}"
        );
        assert!(
            !shown.contains(&ItemId(2)),
            "trashed item 2 excluded: {shown:?}"
        );
        assert!(
            !shown.contains(&ItemId(3)),
            "locked-folder item 3 excluded: {shown:?}"
        );

        // An empty Tag Group matches zero items (never widens to all items).
        assert!(s.create_tag_group_now("EmptyGroup", Some("#30A46C")));
        let empty_id = s
            .tag_groups
            .iter()
            .find(|g| g.name == "EmptyGroup")
            .expect("empty group")
            .id;
        s.apply_tag_group_filter(empty_id);
        assert_eq!(s.store.len(), 0, "empty tag group must match 0 items");

        // Rename preserves collapsed state and updates name + color.
        let style_section = crate::state::TagSection::Group(style_id);
        s.toggle_tag_group_collapsed(&style_section);
        assert!(s.is_tag_group_collapsed(&style_section));
        assert!(s.rename_tag_group_now(style_id, "Medium", Some("#E5484D")));
        assert!(s.is_tag_group_collapsed(&style_section));
        assert_eq!(
            s.tag_group(style_id)
                .map(|g| (g.name.as_str(), g.color_hex.as_str())),
            Some(("Medium", "#E5484D"))
        );

        // Read-Only Mode blocks create / rename / delete.
        s.prefs.read_only_mode = true;
        assert!(!s.create_tag_group_now("Blocked", None));
        assert!(!s.rename_tag_group_now(style_id, "BlockedRename", None));
        assert!(!s.delete_tag_group_now(style_id));
        s.open_create_tag_group();
        assert_eq!(s.dialog, None, "dialog blocked in read-only mode");
        s.prefs.read_only_mode = false;

        // Delete Tag Group ungroups its tags without deleting tags or items.
        s.apply_tag_group_filter(style_id);
        assert!(s.delete_tag_group_now(style_id));
        assert!(s.tag_group(style_id).is_none());
        assert_eq!(
            s.active_tag_group, None,
            "deleting active group clears filter"
        );
        assert!(s.tag_catalog.contains_key(&t_water), "tag preserved");
        assert!(s.tag_catalog.contains_key(&t_oil), "tag preserved");
        assert_eq!(s.tag_catalog[&t_water].group, "General");

        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn eaglepack_round_trip_preserves_items_tags_urls_notes_comments_ratings_and_folders() {
        let (mut src_state, src_dir) = live("eaglepack-src");
        let src_lib = src_state.live_library.clone().unwrap();
        let work = tempfile::tempdir().expect("tempdir");

        // Import a real PNG so original bytes exist in uploads/.
        let img_path = work.path().join("concept_art.png");
        write_png(&img_path, 140);
        let orig_bytes = std::fs::read(&img_path).unwrap();

        let root_f = src_lib
            .create_folder("Projects", None)
            .expect("Projects")
            .id;
        let child_f = src_lib
            .create_folder("Keyframes", Some(root_f))
            .expect("Keyframes")
            .id;
        src_state.reload_library_metadata();

        src_state.open_folder_generic(child_f);
        src_state.import_paths(vec![img_path]);
        let item_id = store_item_ids(&src_state)[0];

        // Populate rich metadata: rating, URL, annotation, tags + tag group, and comment.
        src_state.apply_item_rating(item_id, 5);
        src_state.apply_item_url(item_id, "https://example.com/keyframe".to_string());
        src_state.apply_item_annotation(item_id, "Warm sunset key light".to_string());
        assert!(src_state.create_tag_group_now("Lighting", Some("#F76B15")));
        src_state.apply_items_add_tag(&[item_id], "golden-hour");
        src_state.apply_items_add_tag(&[item_id], "concept");
        let gh_tag = src_state.tag_id_by_name("golden-hour").expect("tag");
        assert!(src_state.set_tag_group_now(gh_tag, "Lighting", None));

        // Add an item comment directly in `item_comments`.
        {
            let db = phoenix_db::PhoenixDb::open(&src_lib.db_path).unwrap();
            phoenix_db::comments::upsert_comment(
                db.conn(),
                &phoenix_core::ItemComment {
                    item_id,
                    id: "CMT0000000042".into(),
                    anchor: phoenix_core::CommentAnchor::Region {
                        x: 1.0,
                        y: 2.0,
                        width: 3.0,
                        height: 4.0,
                    },
                    text: "Check silhouette contrast".into(),
                    created_at_ms: 1_700_000_001_000,
                    modified_at_ms: 1_700_000_001_000,
                    eagle_extra_json: None,
                },
            )
            .expect("upsert comment");
        }

        // Export via selection `.eaglepack`.
        src_state.select_single(item_id);
        let pack_path = work.path().join("shared.eaglepack");
        src_state.run_export(ExportKind::EaglePack, pack_path.clone());
        assert!(
            pack_path.is_file(),
            "archive written: {:?}",
            src_state.status_toast
        );

        // Also test folder subtree export.
        let folder_pack = work.path().join("folder_export.eaglepack");
        src_state.export_folder_eaglepack(root_f, folder_pack.clone());
        assert!(
            folder_pack.is_file(),
            "folder archive written: {:?}",
            src_state.status_toast
        );

        // Import into a brand-new Suzaku library.
        let (mut dst_state, dst_dir) = live("eaglepack-dst");
        let dst_lib = dst_state.live_library.clone().unwrap();
        let before_count = dst_state.total_items;
        dst_state.import_paths(vec![pack_path]);
        assert_eq!(dst_state.total_items, before_count + 1);

        let imported_folder_root = dst_state
            .folders
            .iter()
            .find(|f| f.name == "Projects" && f.parent_id.is_none())
            .expect("Projects folder restored")
            .id;
        let imported_folder_child = dst_state
            .folders
            .iter()
            .find(|f| f.name == "Keyframes" && f.parent_id == Some(imported_folder_root))
            .expect("Keyframes child folder restored")
            .id;

        // Open restored child folder and inspect the imported item.
        dst_state.open_folder_generic(imported_folder_child);
        assert_eq!(dst_state.store.len(), 1);
        let imported_id = store_item_ids(&dst_state)[0];
        let (restored, _) = dst_lib
            .get_item_detail(imported_id)
            .expect("detail")
            .expect("restored item");
        assert_eq!(restored.rating, 5);
        assert_eq!(
            restored.url.as_deref(),
            Some("https://example.com/keyframe")
        );
        assert_eq!(
            restored.annotation.as_deref(),
            Some("Warm sunset key light")
        );
        assert!(restored.folders.contains(&imported_folder_child));

        let tag_names: Vec<String> = restored
            .tags
            .iter()
            .filter_map(|t| dst_state.tag_catalog.get(&t.tag_id).map(|i| i.name.clone()))
            .collect();
        assert!(
            tag_names.contains(&"golden-hour".to_string()),
            "{tag_names:?}"
        );
        assert!(tag_names.contains(&"concept".to_string()), "{tag_names:?}");
        assert!(
            dst_state.tag_groups.iter().any(|g| g.name == "Lighting"),
            "tag group restored: {:?}",
            dst_state.tag_groups
        );

        let dst_db = phoenix_db::PhoenixDb::open(&dst_lib.db_path).unwrap();
        let restored_comments =
            phoenix_db::comments::list_comments(dst_db.conn(), imported_id).expect("comments");
        assert_eq!(restored_comments.len(), 1);
        assert_eq!(restored_comments[0].text, "Check silhouette contrast");

        let restored_orig = dst_state
            .item_original_path(imported_id)
            .expect("restored original path");
        assert_eq!(std::fs::read(&restored_orig).unwrap(), orig_bytes);

        drop(dst_db);
        drop(src_state);
        drop(dst_state);
        let _ = std::fs::remove_dir_all(src_dir);
        let _ = std::fs::remove_dir_all(dst_dir);
    }

    #[test]
    fn eaglepack_security_locked_folder_exclusion_readonly_and_malicious_archives() {
        let (mut s, dir) = live("eaglepack-security");
        let lib = s.live_library.clone().unwrap();
        let work = tempfile::tempdir().expect("tempdir");

        let img_ok = work.path().join("public.png");
        let img_secret = work.path().join("secret.png");
        write_png(&img_ok, 80);
        write_png(&img_secret, 200);

        let pub_folder = lib.create_folder("Public", None).expect("Public").id;
        let vault_folder = lib.create_folder("Vault", None).expect("Vault").id;
        s.reload_library_metadata();

        s.open_folder_generic(pub_folder);
        s.import_paths(vec![img_ok]);
        let pub_id = store_item_ids(&s)[0];

        s.open_folder_generic(vault_folder);
        s.import_paths(vec![img_secret]);
        let secret_id = store_item_ids(&s)[0];

        // Lock the Vault folder.
        {
            let db = phoenix_db::PhoenixDb::open(&lib.db_path).unwrap();
            db.conn()
                .execute(
                    "UPDATE folders SET eagle_extra_json = ?1 WHERE id = ?2",
                    rusqlite::params![r#"{"password":"hash"}"#, vault_folder.0],
                )
                .unwrap();
        }
        s.reload_library_metadata();
        assert!(s.is_folder_locked(vault_folder));

        // 1. Exporting ONLY the locked item fails closed without writing any file.
        s.multi_selection = ids(&[secret_id.0]).into_iter().collect();
        s.selected_item = Some(secret_id);
        let only_locked = work.path().join("only_locked.eaglepack");
        s.run_export(ExportKind::EaglePack, only_locked.clone());
        assert!(
            !only_locked.exists(),
            "locked-only export must not write archive"
        );

        // Exporting the locked folder directly also refuses.
        let locked_folder_pack = work.path().join("locked_folder.eaglepack");
        s.export_folder_eaglepack(vault_folder, locked_folder_pack.clone());
        assert!(!locked_folder_pack.exists());

        // 2. Exporting a mixed selection skips the locked item and exports only the public one.
        s.multi_selection = ids(&[secret_id.0, pub_id.0]).into_iter().collect();
        let mixed_pack = work.path().join("mixed.eaglepack");
        s.run_export(ExportKind::EaglePack, mixed_pack.clone());
        assert!(mixed_pack.is_file());
        let extracted = phoenix_eagle::eaglepack::extract_eaglepack(&mixed_pack).unwrap();
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(extracted.items[0].metadata.name, "public");
        assert!(
            !extracted.folders.iter().any(|f| f.name == "Vault"),
            "locked folder must not leak into archive"
        );

        // 3. Read-Only Mode: exporting is allowed, importing is blocked!
        s.prefs.read_only_mode = true;
        s.multi_selection = ids(&[pub_id.0]).into_iter().collect();
        s.selected_item = Some(pub_id);
        let ro_pack = work.path().join("readonly_export.eaglepack");
        s.run_export(ExportKind::EaglePack, ro_pack.clone());
        assert!(ro_pack.is_file(), "export is read-only safe");

        let count_before_ro_import = s.total_items;
        s.import_paths(vec![ro_pack]);
        assert_eq!(
            s.total_items, count_before_ro_import,
            "import must be blocked in Read-Only Mode"
        );
        s.prefs.read_only_mode = false;

        // 4. Malicious zip-slip archive fails cleanly with zero items or folders added.
        let slip_pack = work.path().join("evil_slip.eaglepack");
        write_minimal_stored_zip(&slip_pack, "../escape.png", b"evil");
        let folders_before = s.folders.len();
        let items_before = s.total_items;
        s.import_paths(vec![slip_pack]);
        assert_eq!(s.total_items, items_before);
        assert_eq!(s.folders.len(), folders_before);

        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pureref_import_end_to_end_opens_board_flushes_dirty_edits_handles_mixed_toast_and_read_only()
    {
        use phoenix_core::board::{BOARD_NOTE_ITEM_ID, load_boards};
        use phoenix_eagle::pureref::fixture::{
            FixtureImage, FixtureNote, build_real_v1, build_real_v2,
        };

        let (mut s, dir) = live("pureref-e2e");
        let work = tempfile::tempdir().unwrap();

        let make_png = |rgba: [u8; 4]| {
            let img = image::RgbaImage::from_pixel(12, 10, image::Rgba(rgba));
            let mut png = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            png
        };
        let png_v2 = make_png([180, 90, 40, 255]);
        let png_v1 = make_png([40, 120, 210, 255]);
        let png_loose = make_png([70, 200, 110, 255]);

        // 1. Create an existing board and leave an UNSAVED debounced sticky-note edit on it
        //    to prove `.pur` import flushes dirty board edits before reloading `boards.json`.
        let existing_id = s
            .create_board(Some("Existing Draft".into()), &[])
            .expect("create existing board");
        let note_id = s
            .add_sticky_note_to_active_board("Unsaved note edit", None)
            .expect("add sticky note");
        // Mutate the note text directly through board API (which marks the board dirty with debounce).
        assert!(s.set_board_item_note(&existing_id, &note_id, "Debounced edit preserved"));
        s.undo.clear();

        // 2. Import a real PureRef 2.x `.pur` board.
        let pur_bytes = build_real_v2(
            Some((0x12, 0x16, 0x1C)),
            &[],
            &[FixtureImage {
                name: "portrait".into(),
                payload: Some(png_v2),
                x: 10.0,
                y: 20.0,
                width: 240,
                height: 200,
                flip_h: true,
                grayscale: true,
                rotation_deg: 90.0,
                opacity: 0.8,
                z_index: 1.0,
                ..Default::default()
            }],
            &[FixtureNote {
                text: "Warm rim light".into(),
                x: 280.0,
                y: 20.0,
                width: 220.0,
                height: 120.0,
                z_index: 2.0,
                rotation_deg: 0.0,
                opacity: 1.0,
                parent_group: None,
            }],
            1, // 1 skipped drawing
            false,
        );
        let pur_path = work.path().join("Lighting Study.pur");
        std::fs::write(&pur_path, &pur_bytes).unwrap();

        let items_before = s.total_items;
        s.import_paths(vec![pur_path.clone()]);

        assert_eq!(s.total_items, items_before + 1);
        // PureRef `.pur` import must not push a half-broken UndoImport that would orphan board cards.
        assert!(!s.undo.can_undo());
        assert_eq!(s.active_view, crate::state::ActiveView::Board);
        assert_eq!(s.board.boards.len(), 2);

        // Verify the unsaved debounced edit on "Existing Draft" was flushed & preserved!
        let existing_after = s
            .board
            .boards
            .iter()
            .find(|b| b.id == existing_id)
            .expect("existing board kept");
        assert_eq!(
            existing_after.items[0].note.as_deref(),
            Some("Debounced edit preserved"),
            "unsaved debounced board edit must be flushed before reloading boards.json"
        );

        let active_id = s.board.active_board_id.clone().expect("opened board");
        let imported_board = s
            .board
            .boards
            .iter()
            .find(|b| b.id == active_id)
            .expect("imported board present");
        assert_eq!(imported_board.name, "Lighting Study");
        assert_eq!(imported_board.background_hex.as_deref(), Some("#12161C"));
        assert_eq!(imported_board.items.len(), 2);
        assert_eq!(imported_board.items[1].item_id, BOARD_NOTE_ITEM_ID);

        let toast = s.status_toast.as_deref().unwrap_or("");
        assert!(toast.contains("Lighting Study"), "toast: {toast}");
        assert!(toast.contains("1 image"), "toast: {toast}");
        assert!(toast.contains("1 note"), "toast: {toast}");
        assert!(toast.contains("1 unsupported drawing"), "toast: {toast}");

        let data_dir = s.boards_data_dir().expect("boards data dir");
        assert_eq!(load_boards(&data_dir).unwrap().len(), 2);

        // 3. Mixed drop (real PureRef 1.x `.pur` + loose new file + loose duplicate file)
        //    reports BOTH the `.pur` board summary AND loose imported + loose duplicate counts.
        let loose_dup_path = work.path().join("loose_dup.png");
        let loose_new_path = work.path().join("loose_new.png");
        std::fs::write(&loose_dup_path, &png_loose).unwrap();
        s.import_paths(vec![loose_dup_path.clone()]);
        std::fs::write(&loose_new_path, make_png([10, 240, 240, 255])).unwrap();

        let v1_bytes = build_real_v1(
            None,
            &[FixtureImage {
                name: "v1_sketch".into(),
                payload: Some(png_v1),
                x: 0.0,
                y: 0.0,
                ..Default::default()
            }],
            &[],
            0,
        );
        let v1_path = work.path().join("Legacy Board.pur");
        std::fs::write(&v1_path, &v1_bytes).unwrap();

        s.import_paths(vec![v1_path, loose_new_path, loose_dup_path]);
        let mixed_toast = s.status_toast.as_deref().unwrap_or("");
        assert!(mixed_toast.contains("Legacy Board"), "toast: {mixed_toast}");
        assert!(
            mixed_toast.contains("Imported 1 file"),
            "mixed toast must report loose new file: {mixed_toast}"
        );
        assert!(
            mixed_toast.contains("1 already in the library"),
            "mixed toast must report loose duplicate: {mixed_toast}"
        );

        // 4. With NotifyKind::Import disabled, re-importing a `.pur` whose images already exist
        //    must NOT fall through to report `.pur`'s internal duplicates as loose duplicates!
        s.prefs.notifications.import_done = false;
        s.status_toast = None;
        s.import_paths(vec![pur_path.clone()]);
        assert_eq!(
            s.status_toast, None,
            "disabled import notifications must not leak .pur internal duplicates as loose duplicates"
        );
        s.prefs.notifications.import_done = true;

        // 5. Read-Only Mode blocks `.pur` import leaving library & boards.json untouched.
        s.prefs.read_only_mode = true;
        let boards_before_ro = load_boards(&data_dir).unwrap();
        let count_before_ro = s.total_items;
        s.import_paths(vec![pur_path]);
        assert_eq!(s.total_items, count_before_ro);
        assert_eq!(load_boards(&data_dir).unwrap(), boards_before_ro);
        s.prefs.read_only_mode = false;

        // 6. Corrupt `.pur` file fails cleanly without creating a board or touching existing ones.
        let bad_pur = work.path().join("corrupt.pur");
        std::fs::write(&bad_pur, b"NOT_A_VALID_PUR_FILE").unwrap();
        s.import_paths(vec![bad_pur]);
        assert_eq!(load_boards(&data_dir).unwrap(), boards_before_ro);
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.contains("failed")),
            "toast: {:?}",
            s.status_toast
        );

        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }
}
