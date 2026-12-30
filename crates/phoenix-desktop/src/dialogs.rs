//! Modal dialogs of the library-management features: folder rename / move / delete, tag rename /
//! merge / group / delete, Empty Trash, Quick Move to Folder, Export, Import by path and the
//! keyboard cheat sheet. One [`Dialog`] is open at a time (`DesktopState::dialog`); picker
//! dialogs list the best fuzzy matches of a 54 k-folder tree (the command palette's matcher).

pub(crate) mod batch_rename;
pub(crate) mod originals;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

use phoenix_core::{FolderId, ItemId, TagGroupId, TagId};
use rune::{
    Align, Color, Cx, El, Key, KeyEvent, TextEdit, Tx, col, el, icon, row, text, text_input,
};

use crate::assets;
use crate::command_palette::{
    fold_unicode, match_score, modal_button, modal_header, modal_panel, modal_scrim, section_label,
    with_alpha,
};
use crate::library::FolderDeleteMode;
use crate::ops::ExportKind;
use crate::state::DesktopState;
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY, TYPE_CONTROL, TYPE_META, TYPE_META_MEDIUM, TYPE_MICRO,
    TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD,
};

/// Rows a picker dialog lists.
pub const PICK_ROWS: usize = 8;

const DIALOG_WIDTH: f32 = 460.0;
const SHORTCUTS_WIDTH: f32 = 640.0;

/// Colours offered for a tag group.
pub const TAG_GROUP_COLORS: [&str; 8] = [
    "#E5484D", "#F76B15", "#F5D90A", "#30A46C", "#12A594", "#3E63DD", "#8E4EC6", "#D6409F",
];

/// The modal dialogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    BatchRename,
    Originals,
    RenameFolder(FolderId),
    /// Rename the Smart Folder whose id is in `DesktopState::dialog_smart_folder` (preset ids
    /// are strings, and an index could point elsewhere once a sync reloads the list).
    RenameSmartFolder,
    /// Confirm deleting the Smart Folder whose id is in `DesktopState::dialog_smart_folder`.
    DeleteSmartFolder,
    /// Create a new moodboard with a user-chosen name (seed selection in `board.dialog_board_seed_items`).
    CreateBoard,
    /// Rename the moodboard whose id is in `DesktopState::board.dialog_board_id`.
    RenameBoard,
    /// Confirm deleting the moodboard whose id is in `DesktopState::board.dialog_board_id`.
    DeleteBoard,
    /// Create a standalone sticky note or edit a moodboard placement's note/caption.
    EditBoardNote,
    DeleteFolder(FolderId),
    /// Pick the new parent of this folder.
    MoveFolder(FolderId),
    /// Pick a folder for the selected items (the `M` shortcut).
    QuickMove,
    /// Explicit Move to Folder. Keep the source fixed while searching for the destination.
    MoveItems(FolderId),
    EmptyTrash,
    /// Confirm bulk-trashing every non-first duplicate across all current groups.
    KeepFirstDuplicates,
    RenameTag(TagId),
    /// Create a new tag at root level (`None`) or as a child of the given parent tag.
    CreateTag(Option<TagId>),
    /// Pick the new parent tag of this tag (`TopLevel` promotes it to root).
    ReparentTag(TagId),
    /// Pick the tag this one is merged into.
    MergeTag(TagId),
    TagGroup(TagId),
    CreateTagGroup,
    RenameTagGroup(TagGroupId),
    DeleteTagGroup(TagGroupId),
    DeleteTag(TagId),
    Export,
    Shortcuts,
    /// Paste file paths (the fallback when no OS file dialog exists).
    ImportPaths,
    /// "Import from another app": the list of apps a library can be imported from.
    ImportSources,
    /// "Sync from another app": the list of apps the open library syncs from.
    SyncSources,
    /// Select a destination and preview the changes before writing.
    SyncDestinations,
    /// Add a tag to the selected items: pick an existing tag (autocompleted) or create one.
    AddTag,
    /// Write Suzaku's changes back into the adopted Eagle library (`eagle_writeback`).
    SyncToEagle,
    /// Local predictions or positive prompt tags, before any changes are saved.
    ReviewTags,
    /// Confirm restoring a versioned SQLite library backup (saves a Pre-Restore safety copy first).
    RestoreBackup,
}

/// What a picker row stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickTarget {
    Folder(FolderId),
    /// "Top level" in the Move Folder picker.
    TopLevel,
    Tag(TagId),
    /// "Create tag …" at the end of the Add Tag list: the typed text becomes a new tag.
    CreateTag,
}

/// One row of a picker dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickRow {
    pub target: PickTarget,
    pub title: String,
    pub subtitle: String,
}

/// `Group · 12 items` under a tag in a picker (the count is left out while it is loading).
pub(crate) fn tag_pick_subtitle(group: &str, count: Option<u32>) -> String {
    match count {
        Some(1) => format!("{group} · 1 item"),
        Some(n) => format!("{group} · {n} items"),
        None => group.to_string(),
    }
}

/// Splits pasted text into file paths: separated by `;` or new lines, trimmed, one pair of
/// surrounding quotes removed (Explorer's "Copy as path").
pub fn parse_paths(raw: &str) -> Vec<PathBuf> {
    raw.split([';', '\n', '\r'])
        .map(str::trim)
        .map(|p| p.trim_matches('"').trim())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

impl DesktopState {
    /// Opens `dialog` (closing every other overlay) with its text field prefilled.
    pub fn open_dialog(&mut self, dialog: Dialog) {
        self.cancel_originals();
        self.image_export = None;
        // An unsaved Actions draft is hidden while the dialog is up, not discarded.
        self.suspend_actions_panel();
        for overlay in self.open_overlays() {
            self.close_overlay(overlay);
        }
        self.command_palette_open = false;
        self.filter_popover_open = false;
        self.pairing_modal_open = false;
        self.smart_folder_editor_open = false;
        self.smart_folder_clear_confirm = false;
        let mut color = None;
        let initial = match dialog {
            Dialog::RenameFolder(id) => self.folder(id).map(|f| f.name.clone()).unwrap_or_default(),
            Dialog::RenameSmartFolder => self
                .dialog_smart_folder
                .as_deref()
                .and_then(|id| self.smart_folders.iter().find(|p| p.id == id))
                .map(|p| p.name.clone())
                .unwrap_or_default(),
            Dialog::CreateBoard => format!("Board {}", self.board.boards.len() + 1),
            Dialog::RenameBoard => self
                .board
                .dialog_board_id
                .as_deref()
                .and_then(|id| self.board.boards.iter().find(|b| b.id == id))
                .map(|b| b.name.clone())
                .unwrap_or_default(),
            Dialog::EditBoardNote => match self.board.dialog_note_target.as_ref() {
                Some(crate::board::BoardNoteDialogTarget::Existing {
                    board_id,
                    placement_id,
                }) => self
                    .board
                    .boards
                    .iter()
                    .find(|b| b.id == *board_id)
                    .and_then(|b| b.items.iter().find(|it| it.id == *placement_id))
                    .and_then(|it| it.note.clone())
                    .unwrap_or_default(),
                _ => String::new(),
            },
            Dialog::RenameTag(id) => self
                .tag_catalog
                .get(&id)
                .map(|t| t.name.clone())
                .unwrap_or_default(),
            Dialog::TagGroup(id) => {
                let current = self
                    .live_library
                    .as_ref()
                    .and_then(|lib| lib.tag_group_of(id));
                color = current.as_ref().map(|(_, c)| c.clone());
                current.map(|(name, _)| name).unwrap_or_default()
            }
            Dialog::CreateTagGroup => {
                color = Some(TAG_GROUP_COLORS[5].to_string());
                String::new()
            }
            Dialog::RenameTagGroup(id) => {
                let current = self.tag_group(id).cloned();
                color = current.as_ref().map(|g| g.color_hex.clone());
                current.map(|g| g.name).unwrap_or_default()
            }
            _ => String::new(),
        };
        self.dialog_edit = TextEdit::new(&initial);
        self.dialog_text = initial;
        self.dialog_pick = 0;
        self.dialog_color = color;
        if matches!(
            dialog,
            Dialog::AddTag | Dialog::MergeTag(_) | Dialog::ReparentTag(_)
        ) {
            // Usage counts for ranking the tag rows (a no-op once loaded).
            self.ensure_tag_stats();
        }
        if dialog == Dialog::EmptyTrash {
            // The real numbers (what goes, what stays) come from the database, off this thread.
            self.refresh_trash_plan();
        }
        self.dialog = Some(dialog);
    }

    pub fn close_dialog(&mut self) {
        self.cancel_originals();
        self.image_export = None;
        if self.dialog == Some(Dialog::BatchRename) {
            self.batch_rename = Default::default();
        }
        if self.dialog == Some(Dialog::ReviewTags) {
            if self.saving_review() {
                return;
            }
            self.tag_review = None;
        }
        if self.dialog == Some(Dialog::RestoreBackup) {
            self.backup.pending_restore = None;
        }
        self.dialog = None;
        self.dialog_smart_folder = None;
        self.board.dialog_board_id = None;
        self.board.dialog_board_seed_items.clear();
        self.board.dialog_note_target = None;
    }

    /// `M`: the Quick Move picker for the selected items.
    pub fn open_quick_move(&mut self) {
        if self.selection_count() == 0 {
            self.status_toast = Some("Select items first".to_string());
            return;
        }
        self.open_dialog(Dialog::QuickMove);
    }

    /// Whether a text-entry or picker dialog has keyboard focus (global letter shortcuts wait).
    pub fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    /// The rows of the open picker dialog (empty for other dialogs). Cached per query and folder
    /// tree revision, so repainting never re-ranks 54 k folders.
    pub fn dialog_rows(&self) -> Rc<Vec<PickRow>> {
        let Some(dialog) = self.dialog else {
            return Rc::new(Vec::new());
        };
        if !matches!(
            dialog,
            Dialog::MoveFolder(_)
                | Dialog::QuickMove
                | Dialog::MoveItems(_)
                | Dialog::MergeTag(_)
                | Dialog::ReparentTag(_)
                | Dialog::AddTag
        ) {
            return Rc::new(Vec::new());
        }
        let key = PickKey {
            dialog,
            query: self.dialog_text.clone(),
            folders_revision: self.folder_data_revision,
            folders_len: self.folders.len(),
            tags_len: self.tag_catalog.len(),
        };
        PICK_CACHE.with(|cache| {
            if let Some((cached, rows)) = cache.borrow().as_ref()
                && *cached == key
            {
                return Rc::clone(rows);
            }
            let rows = Rc::new(self.compute_pick_rows(dialog, &self.dialog_text));
            *cache.borrow_mut() = Some((key, Rc::clone(&rows)));
            rows
        })
    }

    fn compute_pick_rows(&self, dialog: Dialog, query: &str) -> Vec<PickRow> {
        match dialog {
            Dialog::MoveFolder(id) => {
                let mut excluded = self.descendants_of(id);
                excluded.insert(id);
                let mut rows = Vec::new();
                let needle = fold_unicode(query.trim());
                if needle.is_empty() || "top level".contains(&needle) {
                    rows.push(PickRow {
                        target: PickTarget::TopLevel,
                        title: "Top level".to_string(),
                        subtitle: "Library root".to_string(),
                    });
                }
                rows.extend(self.folder_matches(query, &excluded, PICK_ROWS));
                rows.truncate(PICK_ROWS);
                rows
            }
            Dialog::MoveItems(from) => {
                self.folder_matches(query, &HashSet::from([from]), PICK_ROWS)
            }
            Dialog::QuickMove => self.folder_matches(query, &HashSet::new(), PICK_ROWS),
            Dialog::MergeTag(from) => self.tag_matches(query, from, PICK_ROWS),
            Dialog::ReparentTag(id) => {
                let mut excluded = self.tag_descendants(id);
                excluded.insert(id);
                let mut rows = Vec::new();
                let needle = fold_unicode(query.trim());
                if needle.is_empty() || "top level".contains(&needle) || "root".contains(&needle) {
                    rows.push(PickRow {
                        target: PickTarget::TopLevel,
                        title: "Top level".to_string(),
                        subtitle: "Root tag (no parent)".to_string(),
                    });
                }
                let suggestions = self.suggest_tags_excluding(query, PICK_ROWS, &excluded);
                rows.extend(suggestions.into_iter().map(|tag| {
                    let path = self.tag_ancestor_path(tag.id);
                    let base = tag_pick_subtitle(&tag.group, tag.count);
                    PickRow {
                        target: PickTarget::Tag(tag.id),
                        title: tag.name,
                        subtitle: if path.is_empty() {
                            base
                        } else {
                            format!("{path} · {base}")
                        },
                    }
                }));
                rows.truncate(PICK_ROWS);
                rows
            }
            Dialog::AddTag => {
                let mut rows = self.tag_matches(query, TagId(u32::MAX), PICK_ROWS - 1);
                let typed = query.trim();
                if !typed.is_empty()
                    && !rows
                        .iter()
                        .any(|row| fold_unicode(&row.title) == fold_unicode(typed))
                {
                    rows.push(PickRow {
                        target: PickTarget::CreateTag,
                        title: format!("Create tag “{typed}”"),
                        subtitle: "New tag".to_string(),
                    });
                }
                rows
            }
            _ => Vec::new(),
        }
    }

    /// Every folder below `id` (iterative, cycle-safe walk).
    pub fn descendants_of(&self, id: FolderId) -> HashSet<FolderId> {
        crate::tree_walk::collect_descendants(id, |current| self.child_folder_ids(Some(current)))
    }

    /// `Cosplay / Mira` for a folder's ancestors (empty at the top level). Cycle-safe.
    pub fn folder_ancestor_path(&self, id: FolderId) -> String {
        let first_parent = self.folder(id).and_then(|f| f.parent_id);
        crate::tree_walk::ancestor_path(id, first_parent, |current| {
            self.folder(current).map(|f| (f.name.as_str(), f.parent_id))
        })
    }

    /// The best fuzzy folder matches for `query` (the command palette's matcher, so Japanese
    /// names fold the same way), skipping `excluded`. An empty query lists pinned folders, then
    /// the most recently modified ones. Matching a parent's name also counts, a little less.
    pub fn folder_matches(
        &self,
        query: &str,
        excluded: &HashSet<FolderId>,
        limit: usize,
    ) -> Vec<PickRow> {
        let needle = fold_unicode(query.trim());
        let mut scored: Vec<(i32, usize)> = Vec::new();
        if needle.is_empty() {
            for (index, folder) in self.folders.iter().enumerate() {
                if excluded.contains(&folder.id) {
                    continue;
                }
                let pinned = if folder.pinned { 1_000_000_000 } else { 0 };
                let recency = (folder.modified_at_ms / 1_000).clamp(0, 900_000_000) as i32;
                scored.push((pinned + recency, index));
            }
        } else {
            for (index, folder) in self.folders.iter().enumerate() {
                if excluded.contains(&folder.id) {
                    continue;
                }
                let own = match_score(&fold_unicode(&folder.name), &needle);
                let score = own.or_else(|| {
                    let parent = folder
                        .parent_id
                        .and_then(|p| self.folder(p))
                        .map(|p| p.name.as_str())?;
                    match_score(&fold_unicode(&format!("{parent} {}", folder.name)), &needle)
                        .map(|s| s - 150)
                });
                if let Some(score) = score {
                    scored.push((score + if folder.pinned { 20 } else { 0 }, index));
                }
            }
        }
        let by_rank = |a: &(i32, usize), b: &(i32, usize)| {
            b.0.cmp(&a.0).then_with(|| {
                let (fa, fb) = (&self.folders[a.1], &self.folders[b.1]);
                fold_unicode(&fa.name)
                    .cmp(&fold_unicode(&fb.name))
                    .then(fa.id.0.cmp(&fb.id.0))
            })
        };
        if scored.len() > limit.saturating_mul(64) {
            scored.select_nth_unstable_by(limit, by_rank);
            scored.truncate(limit.saturating_mul(2));
        }
        scored.sort_by(by_rank);
        scored
            .into_iter()
            .take(limit)
            .map(|(_, index)| {
                let folder = &self.folders[index];
                let path = self.folder_ancestor_path(folder.id);
                let count = if folder.item_count == 1 {
                    "1 item".to_string()
                } else {
                    format!("{} items", folder.item_count)
                };
                PickRow {
                    target: PickTarget::Folder(folder.id),
                    title: folder.name.clone(),
                    subtitle: if path.is_empty() {
                        count
                    } else {
                        format!("{path} · {count}")
                    },
                }
            })
            .collect()
    }

    fn tag_matches(&self, query: &str, exclude: TagId, limit: usize) -> Vec<PickRow> {
        let skip: HashSet<TagId> = std::iter::once(exclude).collect();
        self.suggest_tags_excluding(query, limit, &skip)
            .into_iter()
            .map(|tag| PickRow {
                target: PickTarget::Tag(tag.id),
                title: tag.name,
                subtitle: tag_pick_subtitle(&tag.group, tag.count),
            })
            .collect()
    }

    /// Enter / the primary button of the open dialog. `true` when the dialog finished its job
    /// (and closed); a failed action keeps it open with the reason in the toast.
    pub fn dialog_confirm(&mut self) -> bool {
        self.confirm_with_shift(false)
    }

    fn confirm_with_shift(&mut self, shift: bool) -> bool {
        let Some(dialog) = self.dialog else {
            return false;
        };
        // Read-Only Mode: every dialog here but the shortcut sheet writes to the library. The
        // dialog closes so the lock toast is visible.
        if !matches!(
            dialog,
            Dialog::Originals
                | Dialog::Shortcuts
                | Dialog::Export
                | Dialog::ImportSources
                | Dialog::SyncSources
        ) && self.is_read_only()
        {
            self.close_dialog();
            self.reject_if_read_only("change the library");
            return false;
        }
        let text = self.dialog_text.trim().to_string();
        let picked = self.dialog_rows().get(self.dialog_pick).cloned();
        let done = match dialog {
            Dialog::BatchRename => return self.confirm_batch_rename(),
            Dialog::Originals => return false, // Only the explicit relink button may copy files.
            Dialog::RenameFolder(id) => self.rename_folder_recorded(id, &text),
            Dialog::RenameSmartFolder => match self.dialog_smart_folder.clone() {
                Some(id) => self.rename_smart_folder(&id, &text),
                None => true,
            },
            Dialog::DeleteSmartFolder => {
                // Closed either way, so the result toast (Undo, or the error) is visible.
                self.dialog = None;
                match self.dialog_smart_folder.take() {
                    Some(id) => self.delete_smart_folder_recorded(&id),
                    None => true,
                }
            }
            Dialog::CreateBoard => {
                if text.is_empty() {
                    self.status_toast = Some("A moodboard needs a name".to_string());
                    false
                } else {
                    let seed = self.board.dialog_board_seed_items.clone();
                    self.create_board(Some(text), &seed).is_some()
                }
            }
            Dialog::RenameBoard => match self.board.dialog_board_id.clone() {
                Some(id) => self.rename_board(&id, &text),
                None => true,
            },
            Dialog::DeleteBoard => {
                self.dialog = None;
                match self.board.dialog_board_id.take() {
                    Some(id) => self.delete_board(&id),
                    None => true,
                }
            }
            Dialog::EditBoardNote => {
                let raw = self.dialog_text.clone();
                match self.board.dialog_note_target.clone() {
                    Some(crate::board::BoardNoteDialogTarget::New { world_pos }) => {
                        if phoenix_core::board::sanitize_board_note(&raw).is_none() {
                            self.status_toast =
                                Some("Enter note text to add a sticky note".to_string());
                            false
                        } else {
                            self.add_sticky_note_to_active_board(&raw, world_pos)
                                .is_some()
                        }
                    }
                    Some(crate::board::BoardNoteDialogTarget::Existing {
                        board_id,
                        placement_id,
                    }) => self.set_board_item_note(&board_id, &placement_id, &raw),
                    None => true,
                }
            }
            Dialog::DeleteFolder(id) => {
                self.dialog = None;
                self.delete_folder_now(id, FolderDeleteMode::Reparent)
            }
            Dialog::MoveFolder(id) => match picked.map(|r| r.target) {
                Some(PickTarget::Folder(parent)) => self.move_folder_now(id, Some(parent)),
                Some(PickTarget::TopLevel) => self.move_folder_now(id, None),
                _ => false,
            },
            Dialog::QuickMove | Dialog::MoveItems(_) => match picked.map(|r| r.target) {
                Some(PickTarget::Folder(target)) => {
                    let ids = self.selection_ids();
                    let from = match dialog {
                        Dialog::MoveItems(source) => Some(source),
                        Dialog::QuickMove if shift => self.import_target_folder(),
                        _ => None,
                    };
                    self.assign_items_to_folder(&ids, target, from)
                }
                _ => false,
            },
            Dialog::SyncToEagle => {
                // Keep the modal open so progress, cancellation and errors stay accessible.
                match &self.eagle_writeback.stage {
                    crate::eagle_writeback::Stage::Done { .. } => true,
                    crate::eagle_writeback::Stage::Confirm {
                        plan, allow_newer, ..
                    } if plan.is_empty()
                        && (plan.eagle_newer.is_none() || *allow_newer)
                        && plan.eagle_in_use.is_none() =>
                    {
                        true
                    }
                    _ => {
                        self.writeback_confirm();
                        false
                    }
                }
            }
            Dialog::EmptyTrash => {
                // Confirming needs a counted plan: the delete covers exactly what the dialog
                // showed. While counting, or after a failed count, nothing is deleted.
                if self.trash_plan.is_none() {
                    return false;
                }
                self.dialog = None;
                self.empty_trash_now();
                true
            }
            Dialog::KeepFirstDuplicates => {
                self.dialog = None;
                crate::grid::keep_first_in_all_groups(self);
                true
            }
            Dialog::RestoreBackup => {
                self.confirm_restore_backup();
                true
            }
            Dialog::RenameTag(id) => self.rename_tag_now(id, &text),
            Dialog::CreateTag(parent) => self.create_tag_now(&text, parent),
            Dialog::ReparentTag(id) => match picked.map(|r| r.target) {
                Some(PickTarget::Tag(parent)) => self.reparent_tag_now(id, Some(parent)),
                Some(PickTarget::TopLevel) => self.reparent_tag_now(id, None),
                _ => false,
            },
            Dialog::MergeTag(from) => match picked.map(|r| r.target) {
                Some(PickTarget::Tag(into)) => self.merge_tag_now(from, into),
                _ => false,
            },
            Dialog::TagGroup(id) => {
                let color = self.dialog_color.clone();
                self.set_tag_group_now(id, &text, color.as_deref())
            }
            Dialog::CreateTagGroup => {
                let color = self.dialog_color.clone();
                self.create_tag_group_now(&text, color.as_deref())
            }
            Dialog::RenameTagGroup(id) => {
                let color = self.dialog_color.clone();
                self.rename_tag_group_now(id, &text, color.as_deref())
            }
            Dialog::DeleteTagGroup(id) => {
                self.dialog = None;
                self.delete_tag_group_now(id)
            }
            Dialog::DeleteTag(id) => {
                self.dialog = None;
                self.delete_tag_now(id)
            }
            Dialog::AddTag => {
                let ids = self.selection_ids();
                if ids.is_empty() {
                    self.dialog = None;
                    self.status_toast = Some("Select items to tag".to_string());
                    return false;
                }
                let added = match picked.map(|r| r.target) {
                    // Every item already having the tag counts as done (nothing to add).
                    Some(PickTarget::Tag(tag)) => self.apply_items_add_tag_id(&ids, tag).is_some(),
                    Some(PickTarget::CreateTag) if !text.is_empty() => {
                        self.apply_items_add_tag(&ids, &text).is_some()
                    }
                    _ => false,
                };
                if added {
                    self.dialog = None;
                }
                return added;
            }
            Dialog::Export
            | Dialog::ImportSources
            | Dialog::SyncSources
            | Dialog::SyncDestinations
            | Dialog::ReviewTags => false,
            Dialog::Shortcuts => true,
            Dialog::ImportPaths => {
                let paths = parse_paths(&self.dialog_text);
                if paths.is_empty() {
                    false
                } else {
                    self.dialog = None;
                    self.import_paths(paths);
                    true
                }
            }
        };
        if done {
            self.dialog = None;
            self.dialog_smart_folder = None;
            self.board.dialog_board_id = None;
            self.board.dialog_board_seed_items.clear();
            self.board.dialog_note_target = None;
        }
        done
    }

    /// Opens the New Moodboard naming modal (prefilled with the next default numbered name) and
    /// remembers `item_ids` to seed the board upon confirmation.
    pub fn open_create_board(&mut self, item_ids: Vec<ItemId>) {
        if !self.can_create_board() || !self.flush_dirty_boards_save() {
            return;
        }
        self.board.dialog_board_id = None;
        self.board.dialog_board_seed_items = item_ids;
        self.open_dialog(Dialog::CreateBoard);
    }

    /// Opens the Rename Moodboard dialog for `board_id`.
    pub fn open_rename_board(&mut self, board_id: &str) {
        if self.reject_if_read_only("rename moodboards")
            || !self.flush_dirty_boards_save()
            || !self.board.boards.iter().any(|b| b.id == board_id)
        {
            return;
        }
        self.board.dialog_board_id = Some(board_id.to_string());
        self.open_dialog(Dialog::RenameBoard);
    }

    /// Opens the Delete Moodboard confirmation dialog for `board_id`; nothing is deleted until
    /// confirmed.
    pub fn open_delete_board(&mut self, board_id: &str) {
        if self.reject_if_read_only("delete moodboards")
            || !self.flush_dirty_boards_save()
            || !self.board.boards.iter().any(|b| b.id == board_id)
        {
            return;
        }
        self.board.dialog_board_id = Some(board_id.to_string());
        self.open_dialog(Dialog::DeleteBoard);
    }

    /// Opens the Rename Smart Folder dialog for `preset_id`.
    pub fn open_rename_smart_folder(&mut self, preset_id: &str) {
        if !self.smart_folders.iter().any(|p| p.id == preset_id) {
            return;
        }
        self.dialog_smart_folder = Some(preset_id.to_string());
        self.open_dialog(Dialog::RenameSmartFolder);
    }

    /// Asks to confirm deleting the Smart Folder `preset_id` (the sidebar's Delete Smart Folder;
    /// nothing is deleted until the dialog is confirmed).
    pub fn open_delete_smart_folder(&mut self, preset_id: &str) {
        if self.reject_if_read_only("delete a Smart Folder")
            || !self.smart_folders.iter().any(|p| p.id == preset_id)
        {
            return;
        }
        self.dialog_smart_folder = Some(preset_id.to_string());
        self.open_dialog(Dialog::DeleteSmartFolder);
    }

    /// Renames the Smart Folder `preset_id` (keeping its id and filter) and persists the
    /// list. `false` keeps the dialog open: an empty name, or a failed save (the in-memory
    /// name is restored so the sidebar never shows a rename that was not stored).
    pub fn rename_smart_folder(&mut self, preset_id: &str, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() {
            self.status_toast = Some("A Smart Folder needs a name".to_string());
            return false;
        }
        let Some(index) = self.smart_folders.iter().position(|p| p.id == preset_id) else {
            // Deleted meanwhile (a sync reload): nothing left to rename.
            return true;
        };
        if self.smart_folders[index].name == name {
            return true;
        }
        let old = std::mem::replace(&mut self.smart_folders[index].name, name.to_string());
        if !self.save_smart_folders_to_library() {
            // The save failed (its toast is up): undo the in-memory rename.
            self.smart_folders[index].name = old;
            return false;
        }
        self.status_toast = Some(format!("Renamed Smart Folder “{old}” to “{name}”"));
        true
    }

    /// `delete_folder_now` for the "Delete with Subfolders" button.
    pub fn dialog_delete_folder_cascade(&mut self) {
        if let Some(Dialog::DeleteFolder(id)) = self.dialog {
            self.dialog = None;
            if self.reject_if_item_edit_blocked("delete folders") {
                return;
            }
            self.delete_folder_now(id, FolderDeleteMode::Cascade);
        }
    }
}

// ── Picker cache ───────────────────────────────────────────────────────────────────────────

#[derive(Clone, PartialEq, Eq)]
struct PickKey {
    dialog: Dialog,
    query: String,
    folders_revision: u64,
    folders_len: usize,
    tags_len: usize,
}

thread_local! {
    static PICK_CACHE: RefCell<Option<(PickKey, Rc<Vec<PickRow>>)>> = const { RefCell::new(None) };
}

// ── Keyboard ───────────────────────────────────────────────────────────────────────────────

/// Keys of the dialog's text field: Enter confirms (Shift+Enter makes Quick Move a move), the
/// arrows step the picker, Escape closes.
fn dialog_input_key(state: &mut DesktopState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    dialog_key_action(state, ev)
}

/// [`dialog_input_key`] without the window handle (what the unit tests drive).
pub(crate) fn dialog_key_action(state: &mut DesktopState, ev: &KeyEvent) -> bool {
    if state.dialog == Some(Dialog::EditBoardNote) {
        if (ev.mods.cmd || ev.mods.ctrl) && !ev.mods.alt && matches!(ev.key, Key::Enter) {
            state.dialog_confirm();
            return true;
        }
        if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
            return false;
        }
        return match &ev.key {
            Key::Escape => {
                state.close_dialog();
                true
            }
            Key::Enter if !ev.mods.shift => {
                state.dialog_confirm();
                true
            }
            // Let Shift+Enter insert a newline and Up/Down navigate lines inside the multiline note.
            _ => false,
        };
    }
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return false;
    }
    match &ev.key {
        Key::Escape => {
            state.close_dialog();
            true
        }
        Key::Enter => {
            state.confirm_with_shift(ev.mods.shift);
            true
        }
        Key::Down => {
            let last = state.dialog_rows().len().saturating_sub(1);
            state.dialog_pick = (state.dialog_pick + 1).min(last);
            true
        }
        Key::Up => {
            state.dialog_pick = state.dialog_pick.saturating_sub(1);
            true
        }
        _ => false,
    }
}

fn close_dialog(state: &mut DesktopState) {
    state.close_dialog();
}

// ── View ───────────────────────────────────────────────────────────────────────────────────

/// The open dialog as a modal over the window.
pub fn dialog_view(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    let (window_w, _) = cx.window_size();
    let Some(dialog) = state.dialog else {
        return el();
    };
    if dialog == Dialog::ReviewTags {
        return crate::tag_review::dialog(state, theme, cx.window_size());
    }
    let wide = if matches!(
        dialog,
        Dialog::Shortcuts | Dialog::BatchRename | Dialog::Originals
    ) {
        SHORTCUTS_WIDTH
    } else {
        DIALOG_WIDTH
    };
    let width = wide.min((window_w - 32.0).max(320.0));
    let (glyph, title) = dialog_title(dialog);
    let panel = modal_panel("dialog-panel", width, theme, close_dialog)
        .child(modal_header(
            "dialog-header",
            "dialog-close",
            glyph,
            title,
            theme,
            close_dialog,
        ))
        .child(
            col()
                .w_full()
                .max_h((cx.window_size().1 - 84.0).max(180.0))
                .scroll(rune::ScrollSpec::default())
                .child(dialog_body(state, theme, dialog)),
        );
    modal_scrim("dialog-scrim", theme, close_dialog, panel)
}

fn dialog_title(dialog: Dialog) -> (&'static rune::Icon, &'static str) {
    match dialog {
        Dialog::Originals => (&assets::REFRESH, "Find Missing Originals"),
        Dialog::BatchRename => (&assets::KEYBOARD, "Rename Selected Items"),
        Dialog::RenameFolder(_) => (&assets::FOLDER_SIMPLE, "Rename Folder"),
        Dialog::RenameSmartFolder => (&assets::SMART_FOLDER, "Rename Smart Folder"),
        Dialog::DeleteSmartFolder => (&assets::TRASH, "Delete Smart Folder"),
        Dialog::CreateBoard => (&assets::SQUARES_FOUR, "New Moodboard"),
        Dialog::RenameBoard => (&assets::SQUARES_FOUR, "Rename Moodboard"),
        Dialog::DeleteBoard => (&assets::TRASH, "Delete Moodboard"),
        Dialog::EditBoardNote => (&assets::CAPTIONS, "Board Note"),
        Dialog::DeleteFolder(_) => (&assets::TRASH, "Delete Folder"),
        Dialog::MoveFolder(_) => (&assets::FOLDER_OPEN, "Move Folder"),
        Dialog::QuickMove => (&assets::FOLDER_OPEN, "Add to Folder"),
        Dialog::MoveItems(_) => (&assets::FOLDER_OPEN, "Move to Folder"),
        Dialog::EmptyTrash => (&assets::TRASH, "Empty Trash"),
        Dialog::KeepFirstDuplicates => (&assets::TRASH, "Keep First in All Groups"),
        Dialog::RenameTag(_) => (&assets::TAG_ICON, "Rename Tag"),
        Dialog::CreateTag(None) => (&assets::TAG_ICON, "New Tag"),
        Dialog::CreateTag(Some(_)) => (&assets::TAG_ICON, "New Child Tag"),
        Dialog::ReparentTag(_) => (&assets::TAG_ICON, "Move Tag Under…"),
        Dialog::MergeTag(_) => (&assets::TAG_ICON, "Merge Tag"),
        Dialog::TagGroup(_) => (&assets::COLOR_WHEEL, "Tag Group"),
        Dialog::CreateTagGroup => (&assets::TAG_ICON, "New Tag Group"),
        Dialog::RenameTagGroup(_) => (&assets::TAG_ICON, "Rename Tag Group"),
        Dialog::DeleteTagGroup(_) => (&assets::TRASH, "Delete Tag Group"),
        Dialog::DeleteTag(_) => (&assets::TRASH, "Delete Tag"),
        Dialog::Export => (&assets::EXPORT, "Export Selection"),
        Dialog::Shortcuts => (&assets::KEYBOARD, "Keyboard Shortcuts"),
        Dialog::ImportPaths => (&assets::IMPORT, "Import Files"),
        Dialog::ImportSources => (&assets::IMPORT, "Import from Another App"),
        Dialog::SyncSources => (&assets::REFRESH, "Sync from Another App"),
        Dialog::SyncDestinations => (&assets::REFRESH, "Sync to Another App"),
        Dialog::AddTag => (&assets::TAG_ICON, "Add Tag"),
        Dialog::SyncToEagle => (&assets::REFRESH, "Sync to Eagle"),
        Dialog::ReviewTags => (&assets::SPARKLE, "Review tags"),
        Dialog::RestoreBackup => (&assets::REFRESH, "Restore Library Backup"),
    }
}

fn dialog_body(state: &DesktopState, theme: &PhoenixTheme, dialog: Dialog) -> El {
    match dialog {
        Dialog::BatchRename => batch_rename::view(state, theme),
        Dialog::Originals => originals::view(state, theme),
        Dialog::RenameFolder(_) => text_dialog(
            state,
            theme,
            "Folder name",
            "Folder name",
            "Rename",
            "dialog-primary",
        ),
        Dialog::RenameSmartFolder => text_dialog(
            state,
            theme,
            "Smart Folder name",
            "Smart Folder name",
            "Rename",
            "dialog-primary",
        ),
        Dialog::CreateBoard => text_dialog(
            state,
            theme,
            "Moodboard name",
            "Moodboard name",
            "Create",
            "dialog-primary",
        ),
        Dialog::RenameBoard => text_dialog(
            state,
            theme,
            "Moodboard name",
            "Moodboard name",
            "Rename",
            "dialog-primary",
        ),
        Dialog::EditBoardNote => board_note_dialog(state, theme),
        Dialog::RenameTag(_) => text_dialog(
            state,
            theme,
            "Tag name",
            "Tag name",
            "Rename",
            "dialog-primary",
        ),
        Dialog::CreateTag(parent) => {
            let prompt = if parent.is_some() {
                "Child tag name"
            } else {
                "Tag name"
            };
            text_dialog(state, theme, prompt, "Tag name", "Create", "dialog-primary")
        }
        Dialog::ReparentTag(id) => {
            let name = state
                .tag_catalog
                .get(&id)
                .map(|t| t.name.clone())
                .unwrap_or_default();
            picker_dialog(
                state,
                theme,
                &format!("Move “{name}” under…"),
                "Search parent tags",
                "Move",
                "Enter moves the tag · Pick Top level to promote to root · Esc cancels",
            )
        }
        Dialog::ImportPaths => text_dialog(
            state,
            theme,
            "File or folder paths (separate several with ;)",
            "C:\\Pictures\\set-01; C:\\Pictures\\cover.png",
            "Import",
            "dialog-primary",
        ),
        Dialog::TagGroup(_) => tag_group_dialog(
            state,
            theme,
            "Group name (empty removes the tag from its group)",
            "Save",
        ),
        Dialog::CreateTagGroup => tag_group_dialog(state, theme, "Group name", "Create"),
        Dialog::RenameTagGroup(_) => tag_group_dialog(state, theme, "Group name", "Save"),
        Dialog::DeleteTagGroup(id) => {
            let name = state
                .tag_group(id)
                .map(|g| g.name.clone())
                .unwrap_or_default();
            let count = state.tag_ids_in_group(id).len();
            let msg = if count == 0 {
                format!("Delete the tag group “{name}”? No tags or items will be deleted.")
            } else if count == 1 {
                format!(
                    "Delete the tag group “{name}”? Its 1 tag will become ungrouped. No tags or items will be deleted."
                )
            } else {
                format!(
                    "Delete the tag group “{name}”? Its {count} tags will become ungrouped. No tags or items will be deleted."
                )
            };
            confirm_dialog(
                theme,
                &msg,
                "Delete Group",
                |s: &mut DesktopState, _tx: &mut Tx| {
                    s.dialog_confirm();
                },
                None,
            )
        }
        Dialog::MoveFolder(id) => {
            let name = state.folder(id).map(|f| f.name.clone()).unwrap_or_default();
            picker_dialog(
                state,
                theme,
                &format!("Move “{name}” into…"),
                "Search folders",
                "Move",
                "Enter moves the folder · Esc cancels",
            )
        }
        Dialog::QuickMove | Dialog::MoveItems(_) => {
            let count = state.selection_count();
            let moving = matches!(dialog, Dialog::MoveItems(_));
            let action = if moving { "Move" } else { "Add" };
            let hint = if moving {
                "Enter moves the selection out of the open folder · Esc cancels"
            } else if state.import_target_folder().is_some() {
                "Enter adds to the folder · Shift+Enter moves out of the open folder"
            } else {
                "Enter adds the items to the folder · Esc cancels"
            };
            picker_dialog(
                state,
                theme,
                &format!(
                    "{action} {count} selected item{} to…",
                    if count == 1 { "" } else { "s" }
                ),
                "Search folders",
                action,
                hint,
            )
        }
        Dialog::MergeTag(from) => {
            let name = state
                .tag_catalog
                .get(&from)
                .map(|t| t.name.clone())
                .unwrap_or_default();
            picker_dialog(
                state,
                theme,
                &format!("Merge “{name}” into…"),
                "Search tags",
                "Merge",
                "Items keep one copy of the tag · the merged-away tag is removed",
            )
        }
        Dialog::DeleteFolder(id) => delete_folder_dialog(state, theme, id),
        Dialog::DeleteSmartFolder => {
            let name = state
                .dialog_smart_folder
                .as_deref()
                .and_then(|id| state.smart_folders.iter().find(|p| p.id == id))
                .map(|p| p.name.clone())
                .unwrap_or_default();
            confirm_dialog(
                theme,
                &format!(
                    "Delete the Smart Folder “{name}”? Only the saved filter is removed; no items change. Undo brings it back."
                ),
                "Delete Smart Folder",
                |s: &mut DesktopState, _tx: &mut Tx| {
                    s.dialog_confirm();
                },
                None,
            )
        }
        Dialog::DeleteBoard => {
            let name = state
                .board
                .dialog_board_id
                .as_deref()
                .and_then(|id| state.board.boards.iter().find(|b| b.id == id))
                .map(|b| b.name.clone())
                .unwrap_or_default();
            confirm_dialog(
                theme,
                &format!(
                    "Delete the moodboard “{name}”? This removes the board layout. Your library items stay untouched."
                ),
                "Delete Board",
                |s: &mut DesktopState, _tx: &mut Tx| {
                    s.dialog_confirm();
                },
                None,
            )
        }
        Dialog::DeleteTag(id) => confirm_dialog(
            theme,
            &delete_tag_message(state, id),
            "Delete Tag",
            |s: &mut DesktopState, _tx: &mut Tx| {
                s.dialog_confirm();
            },
            None,
        ),
        Dialog::EmptyTrash => confirm_dialog(
            theme,
            &empty_trash_message(state),
            "Empty Trash",
            |s: &mut DesktopState, _tx: &mut Tx| {
                s.dialog_confirm();
            },
            None,
        ),
        Dialog::KeepFirstDuplicates => {
            let group_count = state.duplicate_groups.len();
            let trash_count: usize = state
                .duplicate_groups
                .iter()
                .map(|g| g.members.len().saturating_sub(1))
                .sum();
            confirm_dialog(
                theme,
                &format!(
                    "Move {trash_count} duplicate {} across {group_count} {} to Trash? The first file in each group will be kept, and source files on disk stay untouched.",
                    if trash_count == 1 { "item" } else { "items" },
                    if group_count == 1 { "group" } else { "groups" },
                ),
                "Move to Trash",
                |s: &mut DesktopState, _tx: &mut Tx| {
                    s.dialog_confirm();
                },
                None,
            )
        }
        Dialog::Export => export_dialog(state, theme),
        Dialog::AddTag => {
            let count = state.selection_count();
            picker_dialog(
                state,
                theme,
                &format!(
                    "Add a tag to {count} selected item{}",
                    if count == 1 { "" } else { "s" }
                ),
                "Search tags or type a new one",
                "Add",
                "↑↓ choose · Enter adds the highlighted tag · the last row creates a new tag · Esc cancels",
            )
        }
        Dialog::ImportSources | Dialog::SyncSources | Dialog::SyncDestinations => {
            app_sources_dialog(state, theme, dialog)
        }
        Dialog::Shortcuts => shortcuts_sheet(state, theme),
        Dialog::SyncToEagle => sync_to_eagle_dialog(state, theme),
        Dialog::ReviewTags => el(), // Has its own fixed footer in dialog_view.
        Dialog::RestoreBackup => confirm_dialog(
            theme,
            &crate::backup_ui::restore_backup_dialog_message(state),
            "Restore Backup",
            |s: &mut DesktopState, _tx: &mut Tx| {
                s.dialog_confirm();
            },
            None,
        ),
    }
}

/// The Sync to Eagle dialog: counting → the counted changes and any warning → progress → result.
fn sync_to_eagle_dialog(state: &DesktopState, theme: &PhoenixTheme) -> El {
    use crate::eagle_writeback::Stage;
    let line = |key: String, text: String, strong: bool| text_line(theme, key, text, strong);
    let mut body = col().key("dialog-body").w_full().padding(14.0).gap(10.0);
    let cancel = |label: &'static str| {
        modal_button(
            "dialog-cancel",
            label,
            false,
            theme,
            |s: &mut DesktopState, _tx: &mut Tx| {
                s.writeback_cancel();
            },
        )
    };
    match &state.eagle_writeback.stage {
        Stage::Idle | Stage::Planning => {
            body = body
                .child(line(
                    "sync-eagle-wait".into(),
                    "Checking what changed in Suzaku since the last sync…".into(),
                    true,
                ))
                .child(
                    row()
                        .key("dialog-actions")
                        .w_full()
                        .child(el().grow(1.0))
                        .child(cancel("Cancel")),
                );
        }
        Stage::Confirm {
            plan,
            allow_newer,
            full,
        } => {
            let mut blocked = false;
            body = body.child(line("sync-eagle-summary".into(), plan.summary(), true));
            if *full {
                body = body.child(line(
                    "sync-eagle-full".into(),
                    format!("Compared {} items with Eagle's files.", plan.checked_items),
                    false,
                ));
            }
            for (i, text) in sync_to_eagle_notes(plan).into_iter().enumerate() {
                body = body.child(line(format!("sync-eagle-note-{i}"), text, false));
            }
            if let Some(reason) = &plan.eagle_in_use {
                blocked = true;
                body = body.child(line("sync-eagle-running".into(), reason.clone(), true));
            }
            if let Some(newer) = &plan.eagle_newer {
                if !*allow_newer {
                    blocked = true;
                    body = body.child(line("sync-eagle-newer".into(), newer.summary(), true));
                } else if newer.root_changed {
                    body = body.child(line("sync-eagle-newer".into(),
                        "Syncing will use Suzaku’s folders and tag groups where they differ from Eagle’s.".into(), true));
                }
            }
            if !blocked && plan.can_override_items() {
                let label = if plan.overwrite_conflicts {
                    "Skip Conflicts"
                } else {
                    "Review Replacements…"
                };
                body = body.child(row().w_full().child(modal_button(
                    "dialog-review-replacements",
                    label,
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.writeback_review_conflicts();
                    },
                )));
            }
            body = body.child(line(
                "sync-eagle-backup".into(),
                "Keep Eagle closed during sync. Suzaku backs up files before replacing them."
                    .into(),
                false,
            ));
            let mut actions = row()
                .key("dialog-actions")
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .pt(4.0);
            if plan.eagle_in_use.is_some() {
                actions = actions.child(modal_button(
                    "dialog-primary",
                    "Check Again",
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.writeback_plan(false, false);
                    },
                ));
            } else if blocked {
                actions = actions
                    .child(modal_button(
                        "dialog-primary",
                        "Import First",
                        true,
                        theme,
                        |s: &mut DesktopState, _tx: &mut Tx| {
                            s.eagle_writeback.stage = Stage::Idle;
                            s.close_dialog();
                            s.request_eagle_sync();
                        },
                    ))
                    .child(modal_button(
                        "dialog-secondary",
                        "Review Sync…",
                        false,
                        theme,
                        |s: &mut DesktopState, _tx: &mut Tx| {
                            s.writeback_allow_newer();
                        },
                    ));
            } else if plan.is_empty() {
                actions = actions.child(modal_button(
                    "dialog-primary",
                    "Done",
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.writeback_cancel();
                    },
                ));
            } else {
                let confirm = if plan.overwrite_conflicts && plan.can_override_items() {
                    "Sync and Replace"
                } else {
                    "Sync to Eagle"
                };
                actions = actions.child(modal_button(
                    "dialog-primary",
                    confirm,
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.dialog_confirm();
                    },
                ));
            }
            if !*full {
                actions = actions.child(modal_button(
                    "dialog-full",
                    "Full Check",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.writeback_plan_full();
                    },
                ));
            }
            body = body.child(actions.child(el().grow(1.0)).child(cancel("Cancel")));
        }
        Stage::Running => {
            let (text, fraction) = state
                .eagle_writeback
                .progress()
                .unwrap_or_else(|| ("Starting…".to_string(), 0.0));
            body = body
                .child(line(
                    "sync-eagle-running-title".into(),
                    "Writing to the Eagle library…".into(),
                    true,
                ))
                .child(line("sync-eagle-progress".into(), text, false))
                .child(
                    el().key("sync-eagle-bar")
                        .w_full()
                        .h(4.0)
                        .radius(2.0)
                        .fill(theme.ctl)
                        .child(
                            el().h(4.0)
                                .radius(2.0)
                                .fill(theme.accent_fill)
                                .w_frac(fraction),
                        ),
                )
                .child(line(
                    "sync-eagle-resume".into(),
                    "Cancel stops after the current item. The next sync resumes where it left off."
                        .into(),
                    false,
                ))
                .child(
                    row()
                        .key("dialog-actions")
                        .w_full()
                        .child(el().grow(1.0))
                        .child(cancel("Cancel")),
                );
        }
        Stage::Done {
            headline, details, ..
        } => {
            body = body.child(line("sync-eagle-done".into(), headline.clone(), true));
            for (i, d) in details.iter().enumerate() {
                body = body.child(line(format!("sync-eagle-detail-{i}"), d.clone(), false));
            }
            body = body.child(
                row()
                    .key("dialog-actions")
                    .w_full()
                    .child(el().grow(1.0))
                    .child(modal_button(
                        "dialog-primary",
                        "Done",
                        true,
                        theme,
                        |s: &mut DesktopState, _tx: &mut Tx| {
                            s.eagle_writeback.stage = Stage::Idle;
                            s.close_dialog();
                        },
                    )),
            );
        }
    }
    body
}

/// The notes under the counts: what the dry run found besides the changes themselves.
pub(crate) fn sync_to_eagle_notes(plan: &phoenix_eagle::sync_back::SyncPlan) -> Vec<String> {
    let mut notes = Vec::new();
    let items = |n: usize| {
        if n == 1 {
            "1 item".to_string()
        } else {
            format!("{n} items")
        }
    };
    if plan.overwrite_conflicts && plan.can_override_items() {
        for (changes, action) in [
            (&plan.conflicting_edits, "replace newer edits on"),
            (
                &plan.conflicting_deletions,
                "move newer versions to Trash for",
            ),
        ] {
            if changes.is_empty() {
                continue;
            }
            let examples = changes
                .examples
                .iter()
                .take(3)
                .map(|item| {
                    let name = if item.name.is_empty() {
                        &item.eagle_id
                    } else {
                        &item.name
                    };
                    let mut label = name.chars().take(28).collect::<String>();
                    if label.len() < name.len() {
                        label.push('…');
                    }
                    label
                })
                .collect::<Vec<_>>()
                .join(", ");
            let more = if changes.len() > 3 {
                format!(" and {} more", changes.len() - 3)
            } else {
                String::new()
            };
            notes.push(format!(
                "Suzaku will {action} {} ({examples}{more}).",
                items(changes.len())
            ));
        }
    }
    if !plan.deleted_items.is_empty() {
        notes.push(format!(
            "Suzaku will move {} to Eagle’s Trash and keep the original files.",
            items(plan.deleted_items.len())
        ));
    }
    if !plan.conflicts.is_empty() {
        notes.push(format!(
            "Suzaku will skip {} because of conflicting source data.",
            items(plan.conflicts.len())
        ));
    }
    if plan.missing_in_eagle > 0 {
        notes.push(format!(
            "Files missing in Eagle for {}. Suzaku will skip them.",
            items(plan.missing_in_eagle)
        ));
    }
    if !plan.unreadable.is_empty() {
        notes.push(format!(
            "Suzaku will skip {} with unreadable files.",
            items(plan.unreadable.len())
        ));
    }
    notes
}

fn text_line(theme: &PhoenixTheme, key: String, message: String, strong: bool) -> El {
    text(message)
        .key(key)
        .font(if strong {
            ui::TYPE_BODY_MEDIUM
        } else {
            TYPE_BODY
        })
        .color(if strong {
            theme.text_primary
        } else {
            theme.text_secondary
        })
        .w_full()
        .wrap()
}

/// Confirmation copy for deleting tag `id`. Leaf tags keep the concise message, while parent
/// tags explicitly state how many direct child tags move up instead of being deleted.
pub(crate) fn delete_tag_message(state: &DesktopState, id: TagId) -> String {
    let name = state
        .tag_catalog
        .get(&id)
        .map(|t| t.name.clone())
        .unwrap_or_default();
    let child_count = state
        .tag_parents
        .iter()
        .filter(|&(&child, &parent)| {
            parent == id && child != id && state.tag_catalog.contains_key(&child)
        })
        .count();
    if child_count == 0 {
        return format!(
            "Delete the tag “{name}”? It is removed from every item that has it. The items themselves stay."
        );
    }
    let parent_name = state
        .tag_parents
        .get(&id)
        .copied()
        .filter(|&pid| pid != id)
        .and_then(|pid| state.tag_catalog.get(&pid))
        .map(|t| t.name.as_str());
    let dest = match parent_name {
        Some(parent) => format!("under “{parent}”"),
        None => "to the top level".to_string(),
    };
    let children_phrase = if child_count == 1 {
        "Its 1 child tag will move".to_string()
    } else {
        format!("Its {child_count} child tags will move")
    };
    format!(
        "Delete the tag “{name}”? {children_phrase} {dest} instead of being deleted. It is removed from every item that has it. The items themselves stay."
    )
}

/// The Empty Trash confirmation text: the real number of items that are deleted and how many
/// stay (Eagle's own trash, still in the Eagle library, which Suzaku never empties).
fn empty_trash_message(state: &DesktopState) -> String {
    let items = |n: u32| {
        if n == 1 {
            "1 item".to_string()
        } else {
            format!("{n} items")
        }
    };
    if let Some(e) = &state.trash_plan_error {
        return format!(
            "Could not count what is in the Trash ({e}). Nothing was deleted. Close this dialog and try again."
        );
    }
    let Some(plan) = state.trash_plan.as_ref() else {
        return "Counting items in the Trash… Files in the source library are safe.".to_string();
    };
    let mut text = format!(
        "Permanently delete {} from Suzaku, including any copies Suzaku imported? Files in the source library will be kept. This cannot be undone.",
        items(plan.purge)
    );
    if plan.kept > 0 {
        text.push_str(&format!(
            " {} stay{} in the Trash because the source library still lists {} as deleted.",
            items(plan.kept),
            if plan.kept == 1 { "s" } else { "" },
            if plan.kept == 1 { "it" } else { "them" },
        ));
    }
    text
}

#[cfg(test)]
pub(crate) fn empty_trash_message_for_test(state: &DesktopState) -> String {
    empty_trash_message(state)
}

/// Multiline sticky-note / card-caption editor dialog capped at `MAX_BOARD_NOTE_CHARS`.
fn board_note_dialog(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let (label, primary, placeholder) = match state.board.dialog_note_target.as_ref() {
        Some(crate::board::BoardNoteDialogTarget::New { .. }) => (
            "Sticky note text",
            "Add Note",
            "Type a note for this moodboard…",
        ),
        Some(crate::board::BoardNoteDialogTarget::Existing {
            board_id,
            placement_id,
        }) => {
            let is_sticky = state
                .board
                .boards
                .iter()
                .find(|b| b.id == *board_id)
                .and_then(|b| b.items.iter().find(|it| it.id == *placement_id))
                .is_some_and(|it| it.is_sticky_note());
            if is_sticky {
                (
                    "Sticky note text (clear text to remove note)",
                    "Save Note",
                    "Edit sticky note…",
                )
            } else {
                (
                    "Card caption (clear text to remove caption)",
                    "Save Caption",
                    "Add a caption for this card…",
                )
            }
        }
        None => ("Note text", "Save", "Type a note…"),
    };
    let char_count = state.dialog_text.chars().count();
    let max_chars = phoenix_core::board::MAX_BOARD_NOTE_CHARS;

    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(
            row()
                .w_full()
                .center_y()
                .child(section_label(label, theme))
                .child(el().grow(1.0))
                .child(
                    text(format!("{char_count} / {max_chars}"))
                        .key("board-note-char-count")
                        .font(TYPE_MICRO)
                        .color(if char_count >= max_chars {
                            theme.accent
                        } else {
                            theme.text_tertiary
                        }),
                ),
        )
        .child(
            col()
                .key("dialog-field-wrap")
                .w_full()
                .min_h(96.0)
                .max_h(180.0)
                .px(10.0)
                .py(8.0)
                .radius(ui::RADIUS_SMALL)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .scroll(rune::ScrollSpec::default())
                .child(
                    text_input(&state.dialog_edit, TYPE_CONTROL)
                        .key("dialog-input")
                        .max_len(max_chars)
                        .w_full()
                        .min_h(76.0)
                        .min_w(0.0)
                        .fill(Color::TRANSPARENT)
                        .focusable(true)
                        .autofocus()
                        .label(label)
                        .placeholder(placeholder, theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .selection_color(with_alpha(theme.accent, 0.25))
                        .on_edit(|s: &mut DesktopState| &mut s.dialog_edit)
                        .on_input_change(|s: &mut DesktopState, _tx| {
                            s.dialog_text.clone_from(&s.dialog_edit.text);
                        })
                        .on_input_key(dialog_input_key),
                ),
        )
        .child(
            text("Enter saves · Shift+Enter adds a line · Esc cancels")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        )
        .child(
            row()
                .key("dialog-actions")
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .pt(4.0)
                .child(modal_button(
                    "dialog-primary",
                    primary,
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.dialog_confirm();
                    },
                ))
                .child(el().grow(1.0))
                .child(modal_button(
                    "dialog-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.close_dialog(),
                )),
        )
}

/// A single-line text prompt with a primary button and Cancel.
fn text_dialog(
    state: &DesktopState,
    theme: &PhoenixTheme,
    label: &'static str,
    placeholder: &'static str,
    primary: &'static str,
    primary_key: &'static str,
) -> El {
    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(section_label(label, theme))
        .child(dialog_field(state, theme, placeholder))
        .child(
            row()
                .key("dialog-actions")
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .pt(4.0)
                .child(modal_button(
                    primary_key,
                    primary,
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.dialog_confirm();
                    },
                ))
                .child(el().grow(1.0))
                .child(modal_button(
                    "dialog-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.close_dialog(),
                )),
        )
}

fn dialog_field(state: &DesktopState, theme: &PhoenixTheme, placeholder: &'static str) -> El {
    row()
        .key("dialog-field-wrap")
        .w_full()
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(
            text_input(&state.dialog_edit, TYPE_CONTROL)
                .key("dialog-input")
                .single_line()
                .max_len(400)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .autofocus()
                .label(placeholder)
                .placeholder(placeholder, theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(|s: &mut DesktopState| &mut s.dialog_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.dialog_text.clone_from(&s.dialog_edit.text);
                    s.dialog_pick = 0;
                })
                .on_input_key(dialog_input_key),
        )
}

/// Search field + ranked rows + a hint line.
fn picker_dialog(
    state: &DesktopState,
    theme: &PhoenixTheme,
    prompt: &str,
    placeholder: &'static str,
    primary: &'static str,
    hint: &str,
) -> El {
    let rows = state.dialog_rows();
    let mut list = col().key("dialog-picks").w_full().gap(2.0);
    if rows.is_empty() {
        list = list.child(
            text("No match")
                .key("dialog-no-match")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .px(8.0)
                .py(6.0),
        );
    }
    for (index, row_data) in rows.iter().enumerate() {
        list = list.child(pick_row(index, row_data, index == state.dialog_pick, theme));
    }
    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(
            text(prompt.to_string())
                .key("dialog-prompt")
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary)
                .w_full()
                .wrap(),
        )
        .child(dialog_field(state, theme, placeholder))
        .child(list)
        .child(
            text(hint.to_string())
                .key("dialog-hint")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .key("dialog-actions")
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .pt(2.0)
                .child(modal_button(
                    "dialog-primary",
                    primary,
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.dialog_confirm();
                    },
                ))
                .child(el().grow(1.0))
                .child(modal_button(
                    "dialog-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.close_dialog(),
                )),
        )
}

fn pick_row(index: usize, data: &PickRow, selected: bool, theme: &PhoenixTheme) -> El {
    let glyph = match data.target {
        PickTarget::Tag(_) => &assets::TAG_ICON,
        PickTarget::CreateTag => &assets::PLUS,
        _ => &assets::FOLDER_SIMPLE,
    };
    row()
        .key(format!("dialog-pick-{index}"))
        .w_full()
        .h(36.0)
        .px(10.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(if selected {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(theme.hover)
        .role("button")
        .label(format!("{} {}", data.title, data.subtitle))
        .focusable(true)
        .on_press(move |s: &mut DesktopState| {
            s.dialog_pick = index;
            s.dialog_confirm();
        })
        .child(icon(glyph, 15.0).color(theme.text_tertiary))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(data.title.clone())
                        .key(format!("dialog-pick-title-{index}"))
                        .font(TYPE_META_MEDIUM)
                        .color(theme.text_primary)
                        .truncate(),
                )
                .child(
                    text(data.subtitle.clone())
                        .key(format!("dialog-pick-sub-{index}"))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .truncate(),
                ),
        )
}

/// The handler of a dialog button.
type ConfirmAction = fn(&mut DesktopState, &mut Tx);

/// A confirmation: the warning text, a destructive primary button, optional second button, Cancel.
fn confirm_dialog(
    theme: &PhoenixTheme,
    message: &str,
    primary: &'static str,
    on_primary: impl Fn(&mut DesktopState, &mut Tx) + 'static,
    secondary: Option<(&'static str, ConfirmAction)>,
) -> El {
    let mut actions = row()
        .key("dialog-actions")
        .w_full()
        .gap(ui::GAP_ROW)
        .center_y()
        .pt(4.0)
        .child(modal_button(
            "dialog-primary",
            primary,
            true,
            theme,
            on_primary,
        ));
    if let Some((label, action)) = secondary {
        actions = actions.child(modal_button(
            "dialog-secondary",
            label,
            false,
            theme,
            action,
        ));
    }
    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(
            text(message.to_string())
                .key("dialog-message")
                .font(TYPE_BODY)
                .color(theme.text_primary)
                .w_full()
                .wrap(),
        )
        .child(actions.child(el().grow(1.0)).child(modal_button(
            "dialog-cancel",
            "Cancel",
            false,
            theme,
            |s: &mut DesktopState, _tx: &mut Tx| s.close_dialog(),
        )))
}

fn delete_folder_dialog(state: &DesktopState, theme: &PhoenixTheme, id: FolderId) -> El {
    let (name, items, children) = state
        .folder(id)
        .map(|f| {
            let meta = state.folder_meta.get(&id);
            (
                f.name.clone(),
                meta.map_or(f.item_count, |m| m.direct_item_count),
                meta.map_or(0, |m| m.child_count),
            )
        })
        .unwrap_or_default();
    let mut message = format!(
        "Delete the folder “{name}”? Its {} stay in the library; they only leave this folder.",
        if items == 1 {
            "1 item".to_string()
        } else {
            format!("{items} items")
        }
    );
    let secondary: Option<(&'static str, ConfirmAction)> = if children > 0 {
        message.push_str(&format!(
            " Its {children} subfolder{} move up one level (or delete them too).",
            if children == 1 { "" } else { "s" }
        ));
        Some((
            "Delete with Subfolders",
            |s: &mut DesktopState, _tx: &mut Tx| {
                s.dialog_delete_folder_cascade();
            },
        ))
    } else {
        None
    };
    confirm_dialog(
        theme,
        &message,
        "Delete Folder",
        |s: &mut DesktopState, _tx: &mut Tx| {
            s.dialog_confirm();
        },
        secondary,
    )
}

fn tag_group_dialog(
    state: &DesktopState,
    theme: &PhoenixTheme,
    name_label: &'static str,
    primary_label: &'static str,
) -> El {
    let mut swatches = row()
        .key("dialog-colors")
        .w_full()
        .gap(ui::GAP_ROW)
        .center_y();
    for (index, hex) in TAG_GROUP_COLORS.iter().enumerate() {
        let selected = state
            .dialog_color
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(hex));
        let color = hex_color(hex);
        let value = (*hex).to_string();
        swatches = swatches.child(
            el().key(format!("dialog-color-{index}"))
                .size(24.0, 24.0)
                .radius(ui::RADIUS_PANEL)
                .fill(color)
                .border(
                    if selected { 2.0 } else { 1.0 },
                    if selected {
                        theme.text_primary
                    } else {
                        theme.border
                    },
                )
                .role("button")
                .label(format!("Group color {hex}"))
                .focusable(true)
                .on_press(move |s: &mut DesktopState| s.dialog_color = Some(value.clone())),
        );
    }
    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(section_label(name_label, theme))
        .child(dialog_field(state, theme, "Group name"))
        .child(section_label("Color", theme))
        .child(swatches)
        .child(
            row()
                .key("dialog-actions")
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .pt(4.0)
                .child(modal_button(
                    "dialog-primary",
                    primary_label,
                    true,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| {
                        s.dialog_confirm();
                    },
                ))
                .child(el().grow(1.0))
                .child(modal_button(
                    "dialog-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.close_dialog(),
                )),
        )
}

/// `#RRGGBB` as a linear colour (grey for anything malformed).
pub fn hex_color(hex: &str) -> Color {
    match crate::theme::parse_hex_rgb(hex) {
        Some((r, g, b)) => crate::theme::rgba(r, g, b, 1.0),
        None => Color {
            r: 0.5,
            g: 0.5,
            b: 0.5,
            a: 1.0,
        },
    }
}

fn image_export_dialog(
    count: usize,
    options: crate::ops::image_export::Options,
    theme: &PhoenixTheme,
) -> El {
    use crate::edit_render::OutFormat::{Jpeg, Png, WebP};
    let choices = || row().w_full().gap(ui::GAP_ROW).flex_wrap().center_y();
    let mut formats = choices();
    for (key, label, format) in [
        ("image-same", "Same format", None),
        ("image-jpg", "JPEG", Some(Jpeg)),
        ("image-png", "PNG", Some(Png)),
        ("image-webp", "WebP", Some(WebP)),
    ] {
        formats = formats.child(modal_button(
            key,
            label,
            options.format == format,
            theme,
            move |s, _| {
                if let Some(o) = &mut s.image_export {
                    o.format = format;
                }
            },
        ));
    }
    let info = format!(
        "{count} selected. Export JPEG, PNG and WebP stills with saved edits. Skip other files and animations."
    );
    let mut body = col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(text_line(theme, "image-export-info".into(), info, false))
        .child(section_label("Output format", theme))
        .child(formats);
    if matches!(options.format, None | Some(Jpeg)) {
        let mut quality = choices();
        for (key, label, value) in [
            ("jpeg-70", "70", 70),
            ("jpeg-85", "85", 85),
            ("jpeg-92", "92", 92),
            ("jpeg-100", "100", 100),
        ] {
            quality = quality.child(modal_button(
                key,
                label,
                options.quality == value,
                theme,
                move |s, _| {
                    if let Some(o) = &mut s.image_export {
                        o.quality = value;
                    }
                },
            ));
        }
        body = body
            .child(section_label("JPEG quality", theme))
            .child(quality);
    }
    let mut limits = choices();
    for (key, label, value) in [
        ("size-full", "Full size", None),
        ("size-4096", "4096", Some(4096)),
        ("size-2048", "2048", Some(2048)),
        ("size-1024", "1024", Some(1024)),
    ] {
        limits = limits.child(modal_button(
            key,
            label,
            options.max_edge == value,
            theme,
            move |s, _| {
                if let Some(o) = &mut s.image_export {
                    o.max_edge = value;
                }
            },
        ));
    }
    body.child(section_label("Maximum long edge in pixels", theme))
        .child(limits)
        .child(choices().child(modal_button(
            "image-gps",
            if options.remove_location {
                "Remove EXIF including GPS · On"
            } else {
                "Remove EXIF including GPS · Off"
            },
            options.remove_location,
            theme,
            |s, _| {
                if let Some(o) = &mut s.image_export {
                    o.remove_location = !o.remove_location;
                }
            },
        )))
        .child(
            choices()
                .child(modal_button("images-back", "Back", false, theme, |s, _| {
                    s.image_export = None
                }))
                .child(el().grow(1.0))
                .child(modal_button(
                    "dialog-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s, _| s.close_dialog(),
                ))
                .child(modal_button(
                    "images-save",
                    "Export images…",
                    true,
                    theme,
                    |s, tx| {
                        if let Some(options) = s.image_export {
                            s.close_dialog();
                            s.begin_export(ExportKind::Images(options), tx);
                        }
                    },
                )),
        )
}

fn export_dialog(state: &DesktopState, theme: &PhoenixTheme) -> El {
    if let Some(options) = state.image_export {
        return image_export_dialog(state.selection_count(), options, theme);
    }
    let count = state.selection_count();
    let button = |key: &'static str, label: &'static str, kind: ExportKind| {
        modal_button(
            key,
            label,
            false,
            theme,
            move |s: &mut DesktopState, tx: &mut Tx| {
                s.close_dialog();
                s.begin_export(kind, tx);
            },
        )
    };
    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(
            text(format!(
                "Export {count} selected item{}: files, converted images, a CSV, a Markdown catalog, a .eaglepack archive, or a standalone .library folder.",
                if count == 1 { "" } else { "s" }
            ))
            .key("dialog-message")
            .font(TYPE_BODY)
            .color(theme.text_primary)
            .w_full()
            .wrap(),
        )
        .child(
            row()
                .key("dialog-actions")
                .w_full()
                .gap(ui::GAP_ROW)
                .flex_wrap()
                .center_y()
                .child(button("export-files", "Files…", ExportKind::Files))
                .child(modal_button("export-images", "Convert images…", false, theme, |s, _| {
                    s.image_export = Some(Default::default());
                }))
                .child(button("export-csv", "CSV…", ExportKind::Csv))
                .child(button("export-markdown", "Markdown…", ExportKind::Markdown))
                .child(button("export-eaglepack", "Archive (.eaglepack)…", ExportKind::EaglePack))
                .child(button("export-eagle", "Library folder (.library)…", ExportKind::EagleLibrary))
                .child(el().grow(1.0))
                .child(modal_button(
                    "dialog-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.close_dialog(),
                )),
        )
}

/// The apps a library can be imported from or synced with. Eagle is the only one for now; a new
/// source is one more entry here. This list is the only place the app names another app.
fn app_sources_dialog(state: &DesktopState, theme: &PhoenixTheme, dialog: Dialog) -> El {
    let sync = dialog == Dialog::SyncSources;
    let outgoing = dialog == Dialog::SyncDestinations;
    let eagle_ready = state.has_adopted_eagle_library();
    let intro = if outgoing {
        if state.can_sync_to_eagle() {
            "Choose the app that should receive your changes. Close that app first. You can review the changes before syncing."
        } else {
            "Open a writable library imported from another app to sync your changes back."
        }
    } else if sync {
        if eagle_ready {
            "Choose the app to read new and changed items from."
        } else {
            "Nothing to sync yet: this library was not imported from another app."
        }
    } else {
        "Pick a source to import. Eagle libraries are read in place; PureRef boards copy their images into Suzaku and create a moodboard."
    };
    let source = if outgoing {
        modal_button(
            "app-destination-eagle",
            "Eagle…",
            true,
            theme,
            |s: &mut DesktopState, _tx: &mut Tx| {
                s.close_dialog();
                s.open_sync_to_eagle();
            },
        )
    } else if sync {
        modal_button(
            "app-source-eagle",
            "Eagle",
            true,
            theme,
            move |s: &mut DesktopState, _tx: &mut Tx| {
                s.close_dialog();
                s.request_eagle_sync();
            },
        )
    } else {
        modal_button(
            "app-source-eagle",
            "Eagle library…",
            true,
            theme,
            |s: &mut DesktopState, tx: &mut Tx| {
                s.close_dialog();
                crate::sidebar::pick_eagle_library(s, tx);
            },
        )
    };
    let mut actions = row()
        .key("dialog-actions")
        .w_full()
        .gap(ui::GAP_ROW)
        .flex_wrap()
        .center_y();
    if dialog == Dialog::ImportSources
        || (sync && eagle_ready)
        || (outgoing && state.can_sync_to_eagle())
    {
        actions = actions.child(source);
    }
    if dialog == Dialog::ImportSources {
        let pureref_btn = if state.is_read_only() {
            el().key("app-source-pureref")
                .h(crate::command_palette::MODAL_BUTTON_HEIGHT)
                .px(14.0)
                .radius(5.0)
                .center()
                .role("button")
                .label("PureRef board (.pur)…")
                .disabled(true)
                .focusable(false)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .opacity(0.45)
                .child(
                    text("PureRef board (.pur)…")
                        .font(ui::TYPE_CONTROL_MEDIUM)
                        .color(theme.text_tertiary),
                )
        } else {
            modal_button(
                "app-source-pureref",
                "PureRef board (.pur)…",
                false,
                theme,
                |s: &mut DesktopState, tx: &mut Tx| {
                    s.close_dialog();
                    s.begin_import_pureref(tx);
                },
            )
        };
        actions = actions.child(pureref_btn);
    }
    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(
            text(intro)
                .key("dialog-message")
                .font(TYPE_BODY)
                .color(theme.text_primary)
                .w_full()
                .wrap(),
        )
        .child(actions.child(el().grow(1.0)).child(modal_button(
            "dialog-cancel",
            "Cancel",
            false,
            theme,
            |s: &mut DesktopState, _tx: &mut Tx| s.close_dialog(),
        )))
}

// ── Keyboard cheat sheet ───────────────────────────────────────────────────────────────────

/// `(section, [(keys, what it does)])`, the single source of the `?` sheet.
pub const SHORTCUT_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Navigate",
        &[
            ("← → ↑ ↓  ·  J K", "Step the selection"),
            ("Home  End  PgUp  PgDn", "Scroll the list"),
            ("[  ]", "Previous / next sibling folder"),
            ("{  }", "Previous / next parent's sibling"),
            ("Alt+←  Alt+→", "Back / forward"),
            ("Ctrl+K", "Command palette"),
            ("Ctrl+F  ·  /", "Focus search"),
            ("R", "Open a random folder"),
        ],
    ),
    (
        "Select",
        &[
            ("Ctrl+A", "Select every item"),
            ("Shift+click", "Select a range"),
            ("Ctrl+click", "Add or remove one item"),
            ("Esc", "Clear the selection"),
        ],
    ),
    (
        "Viewer",
        &[
            ("Space  ·  Enter", "Open / close the viewer"),
            ("F  ·  F11", "Full screen"),
            ("R  ·  H", "Rotate / flip"),
            ("Shift+R  ·  Shift+H", "Rotate left / flip vertically"),
            ("X", "Crop (Enter applies, Esc cancels)"),
            ("N", "Add a note to the image"),
            ("E  ·  B", "Pick a colour / change the background"),
            ("Ctrl+Alt+R", "Reset the image's edits"),
            ("+  −  0", "Zoom in / out / fit"),
            ("S  ·  Tab", "Slideshow / hide the chrome"),
        ],
    ),
    (
        "Video",
        &[
            ("H", "Show player shortcuts"),
            ("Alt+←  Alt+→", "Seek back / forward 10 seconds"),
            ("Alt+0 – 9", "Jump to a tenth of the clip"),
            ("Shift+I", "Show video statistics"),
            ("Shift+S", "Save a screenshot"),
            ("Shift+C", "Set current frame as cover"),
            ("Shift+T", "Switch time display"),
        ],
    ),
    (
        "Rate & tag",
        &[
            ("0 – 5", "Rate (0 clears)"),
            ("L", "Favorite"),
            ("F2", "Rename selected items"),
            ("I", "Show / hide the inspector"),
            ("Tags field", "Type a tag, Enter adds it"),
        ],
    ),
    (
        "Undo",
        &[
            ("Ctrl+Z", "Undo the last edit"),
            ("Ctrl+Shift+Z  ·  Ctrl+Y", "Redo"),
            ("Delete", "Move the selection to the Trash"),
        ],
    ),
    (
        "Folders",
        &[
            ("M", "Move / add the selection to a folder"),
            ("Right-click a folder", "Rename, move, pin, delete"),
            ("Ctrl+Shift+D", "Find duplicates"),
            ("Ctrl+Shift+F", "Filter bar"),
        ],
    ),
    (
        "Import & export",
        &[
            ("Ctrl+I", "Import files (or drop them on the window)"),
            ("Ctrl+V", "Import pasted file paths or http(s) URLs"),
            ("Ctrl+Shift+E", "Export the selection"),
            ("Trash view", "Restore Selected · Restore All · Empty Trash"),
        ],
    ),
    (
        "View",
        &[
            ("C", "Captions"),
            ("Ctrl+=", "More columns (+ adds a column)"),
            ("Ctrl+-", "Fewer columns"),
            ("T", "Dark / light"),
            ("?", "This sheet"),
        ],
    ),
];

/// The keys shown for one sheet row: a row whose documented keys are a rebindable action's
/// default chord shows the user's live binding instead (Settings → Shortcuts).
pub fn live_shortcut_keys(state: &DesktopState, keys: &str) -> String {
    let live = |token: &str| -> String {
        crate::state::ShortcutAction::ALL
            .iter()
            .find(|action| action.default_chord().display_label() == token)
            .map_or_else(
                || token.to_string(),
                |action| state.shortcut_for(*action).display_label(),
            )
    };
    // `F  ·  F11`, `R  ·  H`: each `·`-separated alternative is its own chord.
    keys.split('·')
        .map(|part| {
            let token = part.trim();
            part.replacen(token, &live(token), 1)
        })
        .collect::<Vec<_>>()
        .join("·")
}

fn shortcuts_sheet(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut columns = [
        col().key("shortcuts-left").grow(1.0).min_w(0.0).gap(12.0),
        col().key("shortcuts-right").grow(1.0).min_w(0.0).gap(12.0),
    ];
    for (index, (section, rows)) in SHORTCUT_SECTIONS.iter().enumerate() {
        let mut block = col()
            .key(format!("shortcuts-section-{index}"))
            .w_full()
            .gap(4.0)
            .child(
                text((*section).to_string())
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(theme.text_tertiary),
            );
        for (row_index, (keys, what)) in rows.iter().enumerate() {
            block = block.child(
                row()
                    .key(format!("shortcut-{index}-{row_index}"))
                    .w_full()
                    .gap(ui::GAP_ROW)
                    .center_y()
                    .child(
                        el().h(20.0)
                            .px(6.0)
                            .radius(4.0)
                            .center()
                            .fill(theme.ctl)
                            .border(1.0, theme.border)
                            .child(
                                text(live_shortcut_keys(state, keys))
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(theme.text_primary),
                            ),
                    )
                    .child(
                        text((*what).to_string())
                            .font(TYPE_META)
                            .color(theme.text_secondary)
                            .truncate()
                            .min_w(0.0),
                    ),
            );
        }
        let side = usize::from(index >= SHORTCUT_SECTIONS.len().div_ceil(2));
        let [left, right] = columns;
        columns = if side == 0 {
            [left.child(block), right]
        } else {
            [left, right.child(block)]
        };
    }
    let [left, right] = columns;
    col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(
            row()
                .key("shortcuts-columns")
                .w_full()
                .gap(20.0)
                .child(left)
                .child(right),
        )
        .child(
            text("Letter shortcuts work while no text field has focus.")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::seeded_library;
    use phoenix_core::{EagleId, Folder, ItemId};

    fn folder(id: u32, parent: Option<u32>, name: &str) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None::<EagleId>,
            parent_id: parent.map(FolderId),
            name: name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: i64::from(id) * 1_000,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            item_count: id % 7,
            unseen_count: 0,
            eagle_extra_json: None,
        }
    }

    fn big_state(n: u32) -> DesktopState {
        let mut s = DesktopState::default();
        s.folders.push(folder(1, None, "Cosplay"));
        for id in 2..=n {
            let parent = 1 + (id % 500).max(1);
            s.folders.push(folder(
                id,
                Some(parent.min(id - 1)),
                &format!("Creator {id} - Outfit {}", id % 97),
            ));
        }
        s.folders.push(folder(n + 1, Some(1), "Mira - Maid Café"));
        s.folders
            .push(folder(n + 2, Some(n + 1), "Mira - Nurse Set"));
        s.folders[5].pinned = true;
        s.touch_folder_tree();
        s
    }

    #[test]
    fn quick_move_search_finds_the_right_folder_among_54k() {
        let s = big_state(54_624);
        assert_eq!(s.folders.len(), 54_626);
        let rows = s.folder_matches("mira maid", &HashSet::new(), PICK_ROWS);
        assert!(!rows.is_empty() && rows.len() <= PICK_ROWS);
        assert_eq!(rows[0].title, "Mira - Maid Café", "{rows:?}");
        assert_eq!(rows[0].target, PickTarget::Folder(FolderId(54_625)));
        assert!(
            rows[0].subtitle.starts_with("Cosplay"),
            "the ancestor path is shown: {}",
            rows[0].subtitle
        );

        // A parent's name counts too: this finds the child by "maid" + its parent.
        let kids = s.folder_matches("maid café nurse", &HashSet::new(), PICK_ROWS);
        assert_eq!(kids[0].title, "Mira - Nurse Set");

        // Exclusion (Move Folder never offers itself or its descendants).
        let excluded: HashSet<FolderId> =
            [FolderId(54_625), FolderId(54_626)].into_iter().collect();
        assert!(
            s.folder_matches("mira", &excluded, PICK_ROWS)
                .iter()
                .all(|r| !matches!(r.target, PickTarget::Folder(f) if excluded.contains(&f)))
        );

        // A one-letter query matches thousands of folders but still returns a bounded page.
        assert_eq!(
            s.folder_matches("c", &HashSet::new(), PICK_ROWS).len(),
            PICK_ROWS
        );

        // Empty query: pinned first, then recent.
        let empty = s.folder_matches("", &HashSet::new(), PICK_ROWS);
        assert_eq!(
            empty[0].target,
            PickTarget::Folder(s.folders[5].id),
            "pinned folders lead"
        );
        assert_eq!(empty.len(), PICK_ROWS);
    }

    #[test]
    fn picker_rows_are_cached_per_query_and_follow_the_tree() {
        let mut s = big_state(2_000);
        s.open_dialog(Dialog::QuickMove);
        s.selected_item = Some(ItemId(1));
        s.dialog_text = "mira".to_string();
        let first = s.dialog_rows();
        let second = s.dialog_rows();
        assert!(
            Rc::ptr_eq(&first, &second),
            "same query, same revision: one ranking"
        );
        s.dialog_text = "nurse".to_string();
        assert!(!Rc::ptr_eq(&first, &s.dialog_rows()));
        s.dialog_text = "mira".to_string();
        let third = s.dialog_rows();
        s.folders.push(folder(99_999, None, "Mira extra"));
        s.touch_folder_tree();
        assert!(
            !Rc::ptr_eq(&third, &s.dialog_rows()),
            "a tree edit invalidates the cache"
        );
    }

    #[test]
    fn parse_paths_splits_trims_and_unquotes() {
        assert_eq!(
            parse_paths("  \"C:\\a b\\x.png\" ; /tmp/y.jpg\n\n/tmp/z dir  "),
            vec![
                PathBuf::from("C:\\a b\\x.png"),
                PathBuf::from("/tmp/y.jpg"),
                PathBuf::from("/tmp/z dir")
            ]
        );
        assert!(parse_paths(" ; \n ").is_empty());
    }

    #[test]
    fn shortcut_sheet_lists_every_documented_group() {
        let titles: Vec<&str> = SHORTCUT_SECTIONS.iter().map(|(t, _)| *t).collect();
        for needed in [
            "Navigate",
            "Select",
            "Viewer",
            "Video",
            "Rate & tag",
            "Undo",
            "Folders",
            "Import & export",
        ] {
            assert!(titles.contains(&needed), "missing {needed}");
        }
        let all: String = SHORTCUT_SECTIONS
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(|(k, _)| *k))
            .collect::<Vec<_>>()
            .join(" | ");
        for key in ["Ctrl+Z", "Ctrl+Shift+Z", "Ctrl+I", "Ctrl+Shift+E", "M", "?"] {
            assert!(all.contains(key), "missing key {key}");
        }
    }

    #[test]
    fn hex_colors_parse_and_fall_back_to_grey() {
        let red = hex_color("#FF0000");
        assert!((red.r - 1.0).abs() < 0.01 && red.g < 0.01);
        assert!((hex_color("nope").r - 0.5).abs() < 0.01);
        let _ = seeded_library;
    }

    // ── Dialog flows against a live library ─────────────────────────────────────────────

    use std::sync::Arc;

    use crate::state::ActiveView;

    fn live(tag: &str) -> (DesktopState, PathBuf) {
        let (lib, dir) = seeded_library(tag);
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

    fn key(key: Key, shift: bool) -> KeyEvent {
        KeyEvent {
            key,
            mods: rune::Mods {
                shift,
                ..rune::Mods::default()
            },
        }
    }

    fn type_text(s: &mut DesktopState, text: &str) {
        s.dialog_edit = TextEdit::new(text);
        s.dialog_text = text.to_string();
        s.dialog_pick = 0;
    }

    #[test]
    fn rename_folder_dialog_prefills_validates_and_closes_on_success() {
        let (mut s, dir) = live("dlg-rename");
        s.open_dialog(Dialog::RenameFolder(FolderId(8)));
        assert_eq!(s.dialog_text, "Sib1");
        type_text(&mut s, "   ");
        assert!(!s.dialog_confirm(), "an empty name keeps the dialog open");
        assert!(s.dialog.is_some());
        type_text(&mut s, "Maid Cafe");
        assert!(dialog_key_action(&mut s, &key(Key::Enter, false)));
        assert!(s.dialog.is_none());
        assert_eq!(
            s.folder(FolderId(8)).map(|f| f.name.as_str()),
            Some("Maid Cafe")
        );
        assert!(s.undo_last_edit(), "renames are undoable");
        assert_eq!(s.folder(FolderId(8)).map(|f| f.name.as_str()), Some("Sib1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_folder_dialog_confirms_and_never_deletes_items() {
        let (mut s, dir) = live("dlg-delete");
        s.open_dialog(Dialog::DeleteFolder(FolderId(2)));
        assert!(s.dialog_confirm());
        assert!(s.dialog.is_none() && s.folder(FolderId(2)).is_none());
        assert_eq!(
            s.folder(FolderId(3)).and_then(|f| f.parent_id),
            Some(FolderId(1)),
            "subfolders move up"
        );
        assert_eq!(
            s.live_library
                .as_ref()
                .unwrap()
                .library_counts()
                .total_items,
            7
        );
        // The cascade button removes the subtree.
        s.open_dialog(Dialog::DeleteFolder(FolderId(3)));
        s.dialog_delete_folder_cascade();
        assert!(
            s.dialog.is_none()
                && s.folder(FolderId(3)).is_none()
                && s.folder(FolderId(6)).is_none()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn move_folder_picker_lists_top_level_never_offers_descendants_and_moves() {
        let (mut s, dir) = live("dlg-move");
        s.open_dialog(Dialog::MoveFolder(FolderId(2)));
        let rows = s.dialog_rows();
        assert_eq!(
            rows[0].target,
            PickTarget::TopLevel,
            "an empty query leads with the top level"
        );
        assert!(rows.iter().all(|r| !matches!(r.target, PickTarget::Folder(f) if [2, 3, 4, 5, 6, 7, 8, 9].contains(&f.0))), "the folder and its subtree are not targets: {rows:?}");
        type_text(&mut s, "sib");
        assert!(
            s.dialog_rows().is_empty()
                || s.dialog_rows()
                    .iter()
                    .all(|r| !matches!(r.target, PickTarget::Folder(FolderId(8) | FolderId(9)))),
            "Sib1/Sib2 are descendants of A"
        );
        // Moving B (3) under Sib1 (8) through the picker.
        s.open_dialog(Dialog::MoveFolder(FolderId(3)));
        type_text(&mut s, "sib1");
        assert_eq!(s.dialog_rows()[0].target, PickTarget::Folder(FolderId(8)));
        assert!(s.dialog_confirm());
        assert_eq!(
            s.folder(FolderId(3)).and_then(|f| f.parent_id),
            Some(FolderId(8))
        );
        // And to the top level.
        s.open_dialog(Dialog::MoveFolder(FolderId(3)));
        type_text(&mut s, "top");
        assert_eq!(s.dialog_rows()[0].target, PickTarget::TopLevel);
        assert!(s.dialog_confirm());
        assert_eq!(s.folder(FolderId(3)).and_then(|f| f.parent_id), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_plain_enter_after_a_shift_enter_adds_instead_of_moving() {
        let (mut s, dir) = live("dlg-quick-mode");
        s.include_subfolders = false;
        s.open_folder_generic(FolderId(8));
        s.select_single(ItemId(6));
        s.open_quick_move();
        type_text(&mut s, "zzzz-no-such-folder");
        assert!(dialog_key_action(&mut s, &key(Key::Enter, true)));
        assert_eq!(s.dialog, Some(Dialog::QuickMove));
        type_text(&mut s, "root");
        assert!(dialog_key_action(&mut s, &key(Key::Enter, false)));
        assert!(s.dialog.is_none());
        for folder in [FolderId(1), FolderId(8)] {
            assert!(
                s.live_library
                    .as_ref()
                    .unwrap()
                    .items_in_folder(&[ItemId(6)], folder)
                    .contains(&ItemId(6))
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn explicit_move_removes_only_the_open_membership_by_click_or_enter() {
        for by_key in [true, false] {
            let (mut s, dir) = live(if by_key {
                "dlg-move-key"
            } else {
                "dlg-move-click"
            });
            s.include_subfolders = false;
            s.open_folder_generic(FolderId(8));
            s.select_single(ItemId(6));
            assert!(s.assign_items_to_folder(&[ItemId(6)], FolderId(7), None));
            s.open_dialog(Dialog::MoveItems(FolderId(8)));
            assert!(
                s.dialog_rows()
                    .iter()
                    .all(|r| r.target != PickTarget::Folder(FolderId(8)))
            );
            type_text(&mut s, "root");
            if by_key {
                assert!(dialog_key_action(&mut s, &key(Key::Enter, false)));
            } else {
                assert!(s.dialog_confirm());
            }
            let lib = s.live_library.as_ref().unwrap();
            assert!(lib.items_in_folder(&[ItemId(6)], FolderId(8)).is_empty());
            for folder in [FolderId(1), FolderId(7)] {
                assert!(
                    lib.items_in_folder(&[ItemId(6)], folder)
                        .contains(&ItemId(6))
                );
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn quick_move_assigns_with_enter_and_moves_with_shift_enter() {
        let (mut s, dir) = live("dlg-quick");
        s.open_quick_move();
        assert!(s.dialog.is_none() || !s.selection_ids().is_empty());
        s.select_single(ItemId(5));
        s.open_quick_move();
        assert_eq!(s.dialog, Some(Dialog::QuickMove));
        type_text(&mut s, "sib1");
        assert_eq!(s.dialog_rows()[0].target, PickTarget::Folder(FolderId(8)));
        assert!(dialog_key_action(&mut s, &key(Key::Enter, false)));
        assert!(
            s.live_library
                .as_ref()
                .unwrap()
                .items_in_folder(&[ItemId(5)], FolderId(8))
                .contains(&ItemId(5))
        );
        assert!(
            s.live_library
                .as_ref()
                .unwrap()
                .items_in_folder(&[ItemId(5)], FolderId(7))
                .contains(&ItemId(5)),
            "Enter only adds"
        );

        // Shift+Enter inside the open folder moves out of it.
        s.include_subfolders = false;
        s.open_folder_generic(FolderId(8));
        s.select_single(ItemId(6));
        s.open_quick_move();
        type_text(&mut s, "root");
        assert_eq!(s.dialog_rows()[0].target, PickTarget::Folder(FolderId(1)));
        assert!(dialog_key_action(&mut s, &key(Key::Enter, true)));
        assert!(
            s.live_library
                .as_ref()
                .unwrap()
                .items_in_folder(&[ItemId(6)], FolderId(8))
                .is_empty()
        );
        assert!(
            s.live_library
                .as_ref()
                .unwrap()
                .items_in_folder(&[ItemId(6)], FolderId(1))
                .contains(&ItemId(6))
        );

        // Arrow keys step the highlighted row and clamp at both ends.
        s.select_single(ItemId(1));
        s.open_quick_move();
        type_text(&mut s, "s");
        let n = s.dialog_rows().len();
        assert!(n >= 2);
        for _ in 0..20 {
            dialog_key_action(&mut s, &key(Key::Down, false));
        }
        assert_eq!(s.dialog_pick, n - 1);
        for _ in 0..20 {
            dialog_key_action(&mut s, &key(Key::Up, false));
        }
        assert_eq!(s.dialog_pick, 0);
        assert!(dialog_key_action(&mut s, &key(Key::Escape, false)));
        assert!(s.dialog.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_trash_dialog_deletes_only_after_confirmation() {
        let (mut s, dir) = live("dlg-empty-trash");
        s.apply_items_trash(&[ItemId(1), ItemId(2)]);
        s.open_dialog(Dialog::EmptyTrash);
        assert_eq!(
            s.live_library.as_ref().unwrap().trashed_ids().len(),
            2,
            "opening it deletes nothing"
        );
        s.close_dialog();
        assert_eq!(
            s.live_library.as_ref().unwrap().trashed_ids().len(),
            2,
            "cancelling deletes nothing"
        );
        s.open_dialog(Dialog::EmptyTrash);
        assert!(s.dialog_confirm());
        assert!(s.live_library.as_ref().unwrap().trashed_ids().is_empty());
        assert_eq!(s.trash_count, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_dialog_hides_an_unsaved_actions_draft_and_gives_it_back() {
        let mut s = DesktopState::default();
        crate::actions_ui::open_new_editor(&mut s);
        s.actions.open = true;
        s.actions.editor.as_mut().unwrap().name_edit = TextEdit::new("draft");
        s.open_dialog(Dialog::ImportPaths);
        assert!(!s.actions.open);
        assert_eq!(
            s.actions.editor.as_ref().map(|d| d.name_edit.text.as_str()),
            Some("draft")
        );
        assert!(!s.resume_actions_if_idle(), "not while the dialog is up");
        s.close_dialog();
        assert!(s.resume_actions_if_idle());
        assert!(s.actions.open);
        assert_eq!(
            s.actions.editor.as_ref().map(|d| d.name_edit.text.as_str()),
            Some("draft")
        );
    }

    #[test]
    fn empty_trash_cannot_be_confirmed_while_the_count_failed_or_is_pending() {
        let (mut s, dir) = live("dlg-empty-trash-count");
        s.apply_items_trash(&[ItemId(1), ItemId(2)]);
        s.open_dialog(Dialog::EmptyTrash);
        // A failed count: the dialog says so, never "delete 0 items".
        s.apply_trash_plan(Err("disk I/O error".to_string()));
        let text = empty_trash_message(&s);
        assert!(
            text.contains("Could not count") && text.contains("disk I/O error"),
            "{text}"
        );
        assert!(!text.contains("delete 0"), "{text}");
        assert!(!s.dialog_confirm(), "no confirm without a counted plan");
        assert_eq!(s.live_library.as_ref().unwrap().trashed_ids().len(), 2);
        // Still counting (no plan yet): same.
        s.trash_plan_error = None;
        assert!(!s.dialog_confirm());
        assert_eq!(s.live_library.as_ref().unwrap().trashed_ids().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tag_dialogs_rename_merge_group_and_delete() {
        let (mut s, dir) = live("dlg-tags");
        s.apply_items_add_tag(&[ItemId(1), ItemId(2)], "maid");
        s.apply_items_add_tag(&[ItemId(2)], "cat");
        let (maid, cat) = (
            s.tag_id_by_name("maid").unwrap(),
            s.tag_id_by_name("cat").unwrap(),
        );

        s.open_dialog(Dialog::RenameTag(maid));
        assert_eq!(s.dialog_text, "maid");
        type_text(&mut s, "maid cafe");
        assert!(s.dialog_confirm());
        assert_eq!(s.tag_catalog[&maid].name, "maid cafe");
        s.open_dialog(Dialog::RenameTag(cat));
        type_text(&mut s, "MAID CAFE");
        assert!(!s.dialog_confirm(), "a name clash keeps the dialog open");
        assert!(s.dialog.is_some());

        s.open_dialog(Dialog::MergeTag(maid));
        assert!(
            s.dialog_rows()
                .iter()
                .all(|r| r.target != PickTarget::Tag(maid)),
            "never offers itself"
        );
        type_text(&mut s, "ca");
        assert_eq!(s.dialog_rows()[0].target, PickTarget::Tag(cat));
        assert!(s.dialog_confirm());
        assert!(!s.tag_catalog.contains_key(&maid));

        s.open_dialog(Dialog::TagGroup(cat));
        type_text(&mut s, "Animals");
        s.dialog_color = Some(TAG_GROUP_COLORS[3].to_string());
        assert!(s.dialog_confirm());
        assert_eq!(s.tag_catalog[&cat].group, "Animals");
        s.open_dialog(Dialog::TagGroup(cat));
        assert_eq!(
            s.dialog_text, "Animals",
            "the dialog starts from the current group"
        );
        assert_eq!(s.dialog_color.as_deref(), Some("#30A46C"));
        s.close_dialog();

        s.open_dialog(Dialog::DeleteTag(cat));
        assert!(s.tag_catalog.contains_key(&cat), "opening deletes nothing");
        assert!(s.dialog_confirm());
        assert!(s.tag_catalog.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_by_path_dialog_imports_pasted_paths() {
        let (mut s, dir) = live("dlg-import");
        let src = dir.join("in");
        std::fs::create_dir_all(&src).unwrap();
        let mut img = image::RgbImage::new(4, 4);
        for px in img.pixels_mut() {
            *px = image::Rgb([9, 9, 9]);
        }
        img.save(src.join("a.png")).unwrap();
        s.open_dialog(Dialog::ImportPaths);
        type_text(&mut s, "  ");
        assert!(!s.dialog_confirm(), "nothing to import keeps it open");
        type_text(&mut s, &format!("\"{}\"", src.join("a.png").display()));
        assert!(s.dialog_confirm());
        assert!(s.dialog.is_none());
        assert_eq!(s.total_items, 8);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_a_dialog_closes_every_other_overlay() {
        let mut s = DesktopState {
            command_palette_open: true,
            filter_popover_open: true,
            pairing_modal_open: true,
            smart_folder_editor_open: true,
            ..DesktopState::default()
        };
        s.open_dialog(Dialog::Shortcuts);
        assert!(
            !s.command_palette_open
                && !s.filter_popover_open
                && !s.pairing_modal_open
                && !s.smart_folder_editor_open
        );
        assert!(s.dialog_open());
        assert!(
            s.dialog_confirm() && s.dialog.is_none(),
            "the cheat sheet closes with Enter"
        );
    }

    #[test]
    fn the_shortcut_sheet_shows_live_custom_bindings() {
        let mut s = DesktopState::default();
        assert_eq!(live_shortcut_keys(&s, "C"), "C");
        assert_eq!(live_shortcut_keys(&s, "Ctrl+K"), "Ctrl+K");
        s.bind_shortcut(
            crate::state::ShortcutAction::ToggleCaptions,
            crate::state::KeyChord::plain("G"),
        );
        assert_eq!(
            live_shortcut_keys(&s, "C"),
            "G",
            "a rebound action shows its new key"
        );
        assert_eq!(
            live_shortcut_keys(&s, "Right-click a folder"),
            "Right-click a folder",
            "free-text rows are untouched"
        );
    }

    #[test]
    fn create_and_reparent_tag_dialogs_enforce_cycles_promote_to_root_and_undo() {
        let (mut s, dir) = live("tag-hierarchy");
        // Create root `lighting` via Dialog::CreateTag(None).
        s.open_create_tag(None);
        assert_eq!(s.dialog, Some(Dialog::CreateTag(None)));
        type_text(&mut s, "lighting");
        assert!(s.dialog_confirm());
        let lighting = s.tag_id_by_name("lighting").expect("lighting id");

        // Create child `studio` under `lighting`, and grandchild `rim` under `studio`.
        s.open_create_tag(Some(lighting));
        type_text(&mut s, "studio");
        assert!(s.dialog_confirm());
        let studio = s.tag_id_by_name("studio").expect("studio id");
        assert_eq!(s.tag_parents.get(&studio).copied(), Some(lighting));

        s.open_create_tag(Some(studio));
        type_text(&mut s, "rim");
        assert!(s.dialog_confirm());
        let rim = s.tag_id_by_name("rim").expect("rim id");
        assert_eq!(s.tag_parents.get(&rim).copied(), Some(studio));

        // Reparent dialog for `lighting` excludes `lighting`, `studio`, and `rim` (cycle guard)
        // and offers Top level.
        s.open_reparent_tag(lighting);
        let rows = s.dialog_rows();
        assert!(rows.iter().any(|r| r.target == PickTarget::TopLevel));
        assert!(
            !rows.iter().any(
                |r| matches!(r.target, PickTarget::Tag(t) if t == lighting || t == studio || t == rim)
            ),
            "self and descendants must be excluded from reparent picker"
        );
        s.close_dialog();

        // Reparent `rim` to root via Dialog::ReparentTag(rim) picking TopLevel.
        s.open_reparent_tag(rim);
        assert_eq!(s.dialog_rows()[0].target, PickTarget::TopLevel);
        s.dialog_pick = 0;
        assert!(s.dialog_confirm());
        assert_eq!(s.tag_parents.get(&rim), None);

        // Undo restores `rim` back under `studio`, Redo promotes it back to root.
        assert!(s.undo_last_edit());
        assert_eq!(s.tag_parents.get(&rim).copied(), Some(studio));
        assert!(s.redo_last_edit());
        assert_eq!(s.tag_parents.get(&rim), None);

        // Read-Only Mode blocks opening both dialogs and direct reparenting.
        s.prefs.read_only_mode = true;
        s.open_create_tag(None);
        assert!(s.dialog.is_none());
        assert!(!s.reparent_tag_now(rim, Some(lighting)));
        assert_eq!(s.tag_parents.get(&rim), None);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_ancestor_path_stops_immediately_on_cycles_and_self_parents() {
        let mut s = DesktopState::default();
        let make_folder = |id: u32, parent: Option<u32>, name: &str| phoenix_core::Folder {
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
            item_count: 0,
            eagle_extra_json: None,
        };
        s.folders = vec![
            make_folder(1, Some(2), "Alpha"),
            make_folder(2, Some(1), "Beta"),
            make_folder(3, Some(3), "SelfLoop"),
            make_folder(4, None, "Root"),
            make_folder(5, Some(4), "Child"),
            make_folder(6, Some(5), "Grandchild"),
        ];
        s.touch_folder_rows();

        // 2-node cycle stops at first repeated parent instead of repeating 65 hops.
        assert_eq!(s.folder_ancestor_path(FolderId(1)), "Beta");
        assert_eq!(s.folder_ancestor_path(FolderId(2)), "Alpha");
        // Self-parent stops immediately with empty breadcrumb.
        assert_eq!(s.folder_ancestor_path(FolderId(3)), "");
        // Acyclic chain preserves normal breadcrumb order.
        assert_eq!(s.folder_ancestor_path(FolderId(6)), "Root / Child");
    }

    #[test]
    fn delete_tag_message_explains_child_promotion_for_parent_tags_and_keeps_leaf_copy() {
        let mut s = DesktopState::default();
        let insert_tag = |s: &mut DesktopState, id: u32, name: &str, parent: Option<u32>| {
            s.tag_catalog.insert(
                TagId(id),
                crate::state::TagDisplayInfo {
                    name: name.to_string(),
                    group: String::new(),
                },
            );
            if let Some(p) = parent {
                s.tag_parents.insert(TagId(id), TagId(p));
            }
        };
        insert_tag(&mut s, 1, "Visual", None);
        insert_tag(&mut s, 2, "Lighting", Some(1));
        insert_tag(&mut s, 3, "Studio", Some(2));
        insert_tag(&mut s, 4, "Rim", Some(2));
        insert_tag(&mut s, 5, "Solo", None);

        // Leaf tag keeps existing concise copy.
        assert_eq!(
            delete_tag_message(&s, TagId(5)),
            "Delete the tag “Solo”? It is removed from every item that has it. The items themselves stay."
        );
        // Root parent with 1 direct child states promotion to top level.
        assert_eq!(
            delete_tag_message(&s, TagId(1)),
            "Delete the tag “Visual”? Its 1 child tag will move to the top level instead of being deleted. It is removed from every item that has it. The items themselves stay."
        );
        // Nested parent with 2 direct children states promotion under its parent tag.
        assert_eq!(
            delete_tag_message(&s, TagId(2)),
            "Delete the tag “Lighting”? Its 2 child tags will move under “Visual” instead of being deleted. It is removed from every item that has it. The items themselves stay."
        );
    }
}
