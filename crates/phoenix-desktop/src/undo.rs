//! The bounded Undo / Redo history of desktop edits (`Ctrl+Z`, `Ctrl+Shift+Z` / `Ctrl+Y`).
//!
//! Every recorded step stores BOTH directions as plain [`Edit`] values, captured when the edit was
//! made (the previous value of every touched item), so undoing never has to guess what was
//! there. Executing an edit lives in [`crate::ops`]; this module is only the data and the
//! stacks. Edits made through the daemon, the CLI or the assistant's change sets are not here.
//! Smart Folder deletions and "Update from Current Filter" are steps too (they edit the saved
//! preset list, not items).
//!
//! The stacks of an open library are mirrored into its database (`desktop_undo_journal`,
//! written off the UI thread by [`crate::undo_journal`]), so the history survives a restart or a
//! crash. A step read back after a restart may no longer fit the library (an item was deleted
//! since, a folder id was reused): every step carries a [`StepCheck`] of the rows it names, and
//! `crate::ops` checks it against the library before running it. A step that no longer applies
//! is dropped instead of run, with every older step on its stack.

use std::sync::Arc;

use phoenix_core::{ColorSwatch, FolderId, ItemId, TagId};
use serde::{Deserialize, Serialize};

/// Exact serializable palette swatch for thumbnail undo snapshots (stores `ratio` as IEEE 754 bits
/// so [`ThumbnailSnapshot`] implements `Eq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSwatch {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub ratio_bits: u32,
    pub oklab_bin: u8,
}

impl From<&ColorSwatch> for SavedSwatch {
    fn from(s: &ColorSwatch) -> Self {
        Self {
            r: s.r,
            g: s.g,
            b: s.b,
            ratio_bits: s.ratio.to_bits(),
            oklab_bin: s.oklab_bin,
        }
    }
}

impl SavedSwatch {
    pub fn to_color_swatch(&self) -> ColorSwatch {
        ColorSwatch {
            r: self.r,
            g: self.g,
            b: self.b,
            ratio: f32::from_bits(self.ratio_bits),
            oklab_bin: self.oklab_bin,
        }
    }
}

/// Maximum single uploads thumbnail sidecar size captured for desktop Undo/Redo (2 MiB).
pub const MAX_UNDO_THUMB_BYTES: usize = 2 * 1024 * 1024;

/// Maximum aggregate raw thumbnail snapshot bytes retained across the desktop Undo + Redo stacks
/// (24 MiB), bounding both in-memory usage and `desktop_undo_journal` SQLite size.
pub const UNDO_THUMB_BUDGET_BYTES: usize = 24 * 1024 * 1024;

mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        s.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        if encoded.len() > super::MAX_UNDO_THUMB_BYTES.div_ceil(3) * 4 + 4 {
            return Err(serde::de::Error::custom(
                "thumbnail undo snapshot exceeds size limit",
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(serde::de::Error::custom)?;
        if bytes.len() > super::MAX_UNDO_THUMB_BYTES {
            return Err(serde::de::Error::custom(
                "thumbnail undo snapshot exceeds size limit",
            ));
        }
        Ok(bytes)
    }
}

/// Captured `<data_dir>/uploads/<eagle_id>.info/` thumbnail sidecar bytes for Undo/Redo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedUploadsThumb {
    pub ext: String,
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
}

/// Complete thumbnail + palette + perceptual-hash state for one item, enabling lossless Undo/Redo
/// across both `Set Custom Thumbnail` / `Set Video Cover` and `Reset Thumbnail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbnailSnapshot {
    /// Prior or new sidecar inside `<data_dir>/uploads/<eagle_id>.info/`; `None` means no
    /// uploads override exists (so the adopted Eagle thumbnail or format badge applies).
    pub uploads_thumb: Option<SavedUploadsThumb>,
    pub phash: Option<u64>,
    pub palettes: Vec<SavedSwatch>,
}

impl ThumbnailSnapshot {
    pub fn color_swatches(&self) -> Vec<ColorSwatch> {
        self.palettes
            .iter()
            .map(SavedSwatch::to_color_swatch)
            .collect()
    }
}

use crate::library::{FolderDeleteMode, FolderSnapshot, TagSnapshot, TagUnmerge};
use crate::state::SmartFolderPreset;
use crate::undo_journal::{Journal, JournalOp, LoadedJournal, Stack};

/// Most steps kept; the oldest is dropped first.
pub const UNDO_CAP: usize = 100;

/// A reversible desktop edit. Multi-item variants carry per-item values so one Undo restores
/// every item to exactly what it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Edit {
    Rating(Vec<(ItemId, u8)>),
    Favourite(Vec<(ItemId, bool)>),
    Seen(Vec<(ItemId, bool)>),
    Name(ItemId, String),
    Annotation(ItemId, Option<String>),
    Url(ItemId, Option<String>),
    /// Per-item names, written in one transaction (an Action renaming many items).
    Names(Vec<(ItemId, String)>),
    /// Per-item notes, written in one transaction.
    Annotations(Vec<(ItemId, Option<String>)>),
    /// Per-item source URLs, written in one transaction.
    Urls(Vec<(ItemId, Option<String>)>),
    /// Exactly the assignments inserted by one confirmed review page.
    ReviewedTags {
        #[serde(with = "arc_value")]
        batch: Arc<crate::library::ReviewedTags>,
        add: bool,
    },
    AddTag {
        ids: Vec<ItemId>,
        tag: TagId,
    },
    RemoveTag {
        ids: Vec<ItemId>,
        tag: TagId,
    },
    AddToFolder {
        ids: Vec<ItemId>,
        folder: FolderId,
    },
    RemoveFromFolder {
        ids: Vec<ItemId>,
        folder: FolderId,
    },
    /// Per-item manual positions within one folder (`item_folders.position`).
    FolderPositions {
        folder: FolderId,
        positions: Vec<(ItemId, i64)>,
    },
    Trash(Vec<ItemId>),
    Restore(Vec<ItemId>),
    RenameFolder(FolderId, String),
    /// A non-destructive image edit of one item (`None` = no edit).
    Image(ItemId, Option<phoenix_core::ItemEdit>),
    /// Custom thumbnail override + palette + pHash snapshot of one item.
    Thumbnail(ItemId, Box<ThumbnailSnapshot>),
    /// Renames a tag everywhere.
    RenameTag(TagId, String),
    /// Moves a tag under `parent` (`None` = root level).
    ReparentTag {
        id: TagId,
        parent: Option<TagId>,
    },
    /// Deletes a tag and its assignments (the items stay).
    DeleteTag(TagId),
    /// Puts a deleted tag back: the same id, name, group and assignments.
    RestoreTag(TagSnapshot),
    /// Folds tag `from` into `into` (see `LiveLibrary::merge_tags`).
    MergeTag {
        from: TagId,
        into: TagId,
    },
    /// Takes a merge back: `from` returns with its assignments, `into` loses the assignments
    /// the merge added and gets back the ones it changed.
    UnmergeTag {
        unmerge: TagUnmerge,
        into: TagId,
    },
    /// Moves a folder under `parent` (`None` = top level) at `sort_order` (`None` = last).
    MoveFolder {
        id: FolderId,
        parent: Option<FolderId>,
        sort_order: Option<i64>,
    },
    /// Deletes a folder (never its items).
    DeleteFolder {
        id: FolderId,
        mode: FolderDeleteMode,
    },
    /// Recreates deleted folders (ids, fields, colours and memberships), then moves
    /// `children` (subfolders a delete moved up) back under `(parent, sort_order)`.
    RestoreFolders {
        folders: Vec<FolderSnapshot>,
        children: Vec<(FolderId, FolderId, i64)>,
    },
    /// Takes an import back: its new items go to the Trash, and every folder it created goes
    /// away when nothing but those items is left in it.
    UndoImport {
        items: Vec<ItemId>,
        folders: Vec<FolderId>,
    },
    /// Does an undone import again: the folders its Undo removed come back, then its items
    /// leave the Trash.
    RedoImport {
        items: Vec<ItemId>,
        folders: Vec<FolderSnapshot>,
    },
    /// One comment of one item set to `value` (`None` = the comment does not exist).
    Comment {
        item: ItemId,
        comment_id: String,
        value: Option<Box<phoenix_core::ItemComment>>,
    },
    /// Puts a deleted Smart Folder back at `index` (clamped to the list). A no-op when a preset
    /// with its id is already there, so it never replaces a preset it did not remove.
    RestoreSmartFolder {
        index: usize,
        preset: SmartFolderSnapshot,
    },
    /// Deletes the Smart Folder with this id (a no-op when it is already gone).
    DeleteSmartFolder(String),
    /// Sets the filter of the Smart Folder with the snapshot's id to the snapshot's filter. The
    /// current name is kept (renames are not undo steps); a no-op when the id is gone.
    SmartFolderFilter(SmartFolderSnapshot),
    /// Replaces the placed items of the moodboard with `board_id` with `items`.
    /// A no-op when that moodboard no longer exists.
    BoardItems {
        board_id: String,
        items: BoardItemsSnapshot,
    },
    /// Several edits executed in order (e.g. a move = add to the target + remove from the source).
    Many(Vec<Edit>),
}

/// Who the rows a step names were when it was put on its stack. Ids of items, tags and folders
/// can be reused once a row is gone (none of them is `AUTOINCREMENT`), so before a step runs
/// its rows must still be the same ones, not just rows with the same ids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCheck {
    /// `(id, hash of eagle_id)` of the step's items that were in the library. An id that now
    /// carries another Eagle id names another item; one that is simply gone is left to the
    /// step (a restore skips missing items).
    #[serde(default)]
    pub items: Vec<(ItemId, u32)>,
    /// `(id, name)` of the step's tags that existed.
    #[serde(default)]
    pub tags: Vec<(TagId, String)>,
    /// `(id, eagle_id, name)` of the step's folders that existed. A folder with an Eagle id is
    /// matched by it; one without (made in Suzaku, not synced yet) by its name only, since a
    /// sync may give it an Eagle id later. A Suzaku folder deleted elsewhere whose id and
    /// name were both taken by a new folder cannot be told apart (rare; the step then applies
    /// to the new folder).
    #[serde(default)]
    pub folders: Vec<(FolderId, Option<String>, String)>,
}

/// A Smart Folder preset as an undo step keeps it. Compared by its persisted JSON form (what
/// the library stores), which is `Eq`; the preset's own filter types are only `PartialEq`.
#[derive(Debug, Clone)]
pub struct SmartFolderSnapshot(pub Box<SmartFolderPreset>);

impl SmartFolderSnapshot {
    pub fn new(preset: SmartFolderPreset) -> Self {
        Self(Box::new(preset))
    }
}

impl PartialEq for SmartFolderSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_json() == other.0.to_json()
    }
}

impl Eq for SmartFolderSnapshot {}

// Keep the journal in the same format as the library's saved presets.
impl Serialize for SmartFolderSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SmartFolderSnapshot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        SmartFolderPreset::from_json(&value)
            .map(Self::new)
            .ok_or_else(|| serde::de::Error::custom("invalid Smart Folder snapshot"))
    }
}

/// Snapshot of a moodboard's placed items for single-step Undo/Redo. Compared by its persisted
/// JSON representation so [`Edit`] implements `Eq` despite `f32` item geometry.
#[derive(Debug, Clone)]
pub struct BoardItemsSnapshot(pub Vec<phoenix_core::board::BoardItem>);

impl BoardItemsSnapshot {
    pub fn new(items: Vec<phoenix_core::board::BoardItem>) -> Self {
        Self(items)
    }
}

impl PartialEq for BoardItemsSnapshot {
    fn eq(&self, other: &Self) -> bool {
        serde_json::to_value(&self.0).ok() == serde_json::to_value(&other.0).ok()
    }
}

impl Eq for BoardItemsSnapshot {}

impl Serialize for BoardItemsSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BoardItemsSnapshot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<phoenix_core::board::BoardItem>::deserialize(deserializer).map(Self)
    }
}

/// One step of history: what it was called and how to take it back / do it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoEntry {
    pub label: String,
    pub undo: Edit,
    pub redo: Edit,
    /// The rows the edit the step runs next (its `undo` on the undo stack, its `redo` on the
    /// redo stack) names, as they were when it was put there.
    #[serde(default)]
    pub check: StepCheck,
    /// The step's row in the library's journal, assigned by [`UndoStack::record`].
    #[serde(skip)]
    pub id: u64,
}

impl UndoEntry {
    pub fn new(label: impl Into<String>, undo: Edit, redo: Edit) -> Self {
        Self {
            label: label.into(),
            undo,
            redo,
            check: StepCheck::default(),
            id: 0,
        }
    }
}

/// The bounded undo and redo stacks.
#[derive(Debug, Default)]
pub struct UndoStack {
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    /// Steps ever recorded / times the history was cleared: lets a caller that runs several
    /// recorded edits (an Action) fold exactly the steps they added into one entry.
    recorded: u64,
    cleared: u64,
    /// The next journal row id and stack position (both only ever grow).
    next_id: u64,
    next_pos: i64,
    /// Where the stacks are mirrored; `None` without a library (and for a cloned state).
    journal: Option<Arc<Journal>>,
}

impl Clone for UndoStack {
    /// A copy of the history that is detached from the library's journal: only the state that
    /// owns the journal writes it.
    fn clone(&self) -> Self {
        Self {
            undo: self.undo.clone(),
            redo: self.redo.clone(),
            recorded: self.recorded,
            cleared: self.cleared,
            next_id: self.next_id,
            next_pos: self.next_pos,
            journal: None,
        }
    }
}

fn edit_thumb_bytes(edit: &Edit) -> usize {
    match edit {
        Edit::Thumbnail(_, snap) => snap
            .uploads_thumb
            .as_ref()
            .map_or(0, |thumb| thumb.bytes.len()),
        Edit::Many(list) => list.iter().map(edit_thumb_bytes).sum(),
        _ => 0,
    }
}

fn entry_thumb_bytes(entry: &UndoEntry) -> usize {
    edit_thumb_bytes(&entry.undo) + edit_thumb_bytes(&entry.redo)
}

impl UndoStack {
    /// The history read back from a library's journal, mirrored into `journal` from now on.
    pub fn with_journal(journal: Arc<Journal>, loaded: LoadedJournal) -> Self {
        if !loaded.dropped.is_empty() {
            journal.send(JournalOp::Delete(loaded.dropped));
        }
        let mut stack = Self {
            undo: loaded.undo,
            redo: loaded.redo,
            recorded: 0,
            cleared: 0,
            next_id: loaded.next_id,
            next_pos: loaded.next_pos,
            journal: Some(journal),
        };
        stack.enforce_thumb_budget(false);
        stack
    }

    /// Total raw thumbnail snapshot bytes retained across both `undo` and `redo` stacks.
    pub fn thumbnail_bytes(&self) -> usize {
        self.undo
            .iter()
            .chain(self.redo.iter())
            .map(entry_thumb_bytes)
            .sum()
    }

    /// Evicts the oldest thumbnail entries (preserving non-thumbnail history and, when
    /// `protect_top_undo` is set, the most recently recorded step) until retained thumbnail
    /// snapshot bytes fit within [`UNDO_THUMB_BUDGET_BYTES`].
    fn enforce_thumb_budget(&mut self, protect_top_undo: bool) {
        let mut total = self.thumbnail_bytes();
        if total <= UNDO_THUMB_BUDGET_BYTES {
            return;
        }
        let mut dropped = Vec::new();
        while total > UNDO_THUMB_BUDGET_BYTES {
            let undo_limit = if protect_top_undo {
                self.undo.len().saturating_sub(1)
            } else {
                self.undo.len()
            };
            if let Some(idx) = self.undo[..undo_limit]
                .iter()
                .position(|e| entry_thumb_bytes(e) > 0)
            {
                let evicted = self.undo.remove(idx);
                total = total.saturating_sub(entry_thumb_bytes(&evicted));
                dropped.push(evicted.id);
            } else if let Some(idx) = self.redo.iter().position(|e| entry_thumb_bytes(e) > 0) {
                let evicted = self.redo.remove(idx);
                total = total.saturating_sub(entry_thumb_bytes(&evicted));
                dropped.push(evicted.id);
            } else {
                break;
            }
        }
        if !dropped.is_empty() {
            self.send(JournalOp::Delete(dropped));
        }
    }

    /// The journal the stacks are mirrored into, if any.
    pub fn journal(&self) -> Option<&Arc<Journal>> {
        self.journal.as_ref()
    }

    fn send(&self, op: JournalOp) {
        if let Some(journal) = &self.journal {
            journal.send(op);
        }
    }

    /// Writes `entry` to the journal on top of `stack`.
    fn put(&mut self, stack: Stack, entry: &UndoEntry) {
        let pos = self.next_pos;
        self.next_pos += 1;
        self.send(JournalOp::Put {
            stack,
            pos,
            entry: Box::new(entry.clone()),
        });
    }

    /// Records a new edit. A new edit invalidates everything that was undone before it.
    pub fn record(&mut self, mut entry: UndoEntry) {
        self.recorded += 1;
        self.next_id += 1;
        entry.id = self.next_id;
        let discarded: Vec<u64> = self.redo.drain(..).map(|e| e.id).collect();
        if !discarded.is_empty() {
            self.send(JournalOp::Delete(discarded));
        }
        self.put(Stack::Undo, &entry);
        self.undo.push(entry);
        if self.undo.len() > UNDO_CAP {
            let excess = self.undo.len() - UNDO_CAP;
            let dropped: Vec<u64> = self.undo.drain(..excess).map(|e| e.id).collect();
            self.send(JournalOp::Delete(dropped));
        }
        self.enforce_thumb_budget(true);
    }

    /// The step an Undo would take back next, moved off the undo stack. Hand it back through
    /// [`Self::finish_undo`] once it ran, [`Self::restore_undo`] when it failed, or
    /// [`Self::discard`] when it no longer applies.
    pub fn take_undo(&mut self) -> Option<UndoEntry> {
        self.undo.pop()
    }

    /// The step a Redo would do next, moved off the redo stack (see [`Self::take_undo`]).
    pub fn take_redo(&mut self) -> Option<UndoEntry> {
        self.redo.pop()
    }

    /// An Undo succeeded: the step becomes redoable.
    pub fn finish_undo(&mut self, entry: UndoEntry) {
        self.put(Stack::Redo, &entry);
        self.redo.push(entry);
    }

    /// A Redo succeeded: the step is undoable again (the rest of the redo stack stays).
    pub fn finish_redo(&mut self, entry: UndoEntry) {
        self.put(Stack::Undo, &entry);
        self.undo.push(entry);
    }

    /// An Undo failed: put the step back where it was.
    pub fn restore_undo(&mut self, entry: UndoEntry) {
        self.undo.push(entry);
    }

    /// A Redo failed: put the step back where it was.
    pub fn restore_redo(&mut self, entry: UndoEntry) {
        self.redo.push(entry);
    }

    /// A taken step that no longer fits the library: it leaves the history for good.
    pub fn discard(&mut self, entry: UndoEntry) {
        self.send(JournalOp::Delete(vec![entry.id]));
    }

    /// A taken step that no longer fits the library: it leaves the history, and so
    /// does every step below it on the stack it came from (`undo`: the undo stack), because
    /// each of those would run against state this step should have restored first. The other
    /// stack stays. Returns how many steps went in all.
    pub fn discard_with_older(&mut self, entry: UndoEntry, undo: bool) -> usize {
        let stack = if undo { &mut self.undo } else { &mut self.redo };
        let mut ids: Vec<u64> = stack.drain(..).map(|e| e.id).collect();
        ids.push(entry.id);
        let n = ids.len();
        self.send(JournalOp::Delete(ids));
        n
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    /// The label of the next Undo, for tooltips and toasts.
    pub fn next_undo_label(&self) -> Option<&str> {
        self.undo.last().map(|e| e.label.as_str())
    }

    /// Forgets all history (after a change that edits cannot be replayed across, such as Empty
    /// Trash or an edit too large to record).
    pub fn clear(&mut self) {
        self.cleared += 1;
        self.undo.clear();
        self.redo.clear();
        self.send(JournalOp::Clear);
    }

    /// How many steps were ever recorded (see [`Self::take_recorded_since`]).
    pub fn recorded_count(&self) -> u64 {
        self.recorded
    }

    /// How many times the history was cleared.
    pub fn clear_count(&self) -> u64 {
        self.cleared
    }

    /// Removes and returns, oldest first, the steps recorded after the counters were read as
    /// `(recorded, cleared)`. `None` when the history was cleared meanwhile or a step fell off
    /// the bounded stack, so the caller knows the run can no longer be undone as a whole.
    pub fn take_recorded_since(&mut self, recorded: u64, cleared: u64) -> Option<Vec<UndoEntry>> {
        if self.cleared != cleared {
            return None;
        }
        let added = usize::try_from(self.recorded - recorded).ok()?;
        if added > self.undo.len() {
            return None;
        }
        let at = self.undo.len() - added;
        let taken = self.undo.split_off(at);
        self.send(JournalOp::Delete(taken.iter().map(|e| e.id).collect()));
        Some(taken)
    }
}

/// Serialises an `Arc<T>` as the `T` it points to.
mod arc_value {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(value: &Arc<T>, s: S) -> Result<S::Ok, S::Error> {
        T::serialize(value, s)
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Arc<T>, D::Error> {
        T::deserialize(d).map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(n: u32) -> UndoEntry {
        UndoEntry::new(
            format!("edit {n}"),
            Edit::Rating(vec![(ItemId(n), 0)]),
            Edit::Rating(vec![(ItemId(n), 5)]),
        )
    }

    #[test]
    fn undo_and_redo_walk_the_history_in_lifo_order() {
        let mut stack = UndoStack::default();
        assert!(stack.take_undo().is_none() && stack.take_redo().is_none());
        for n in 1..=3 {
            stack.record(entry(n));
        }
        assert_eq!(stack.next_undo_label(), Some("edit 3"));
        let three = stack.take_undo().expect("3");
        stack.finish_undo(three);
        let two = stack.take_undo().expect("2");
        stack.finish_undo(two);
        assert!(stack.can_redo() && stack.can_undo());
        let again = stack.take_redo().expect("redo 2");
        assert_eq!(again.label, "edit 2");
        stack.finish_redo(again);
        assert_eq!(stack.next_undo_label(), Some("edit 2"));
        assert_eq!((stack.undo_len(), stack.redo_len()), (2, 1));
    }

    #[test]
    fn a_new_edit_discards_the_redo_branch() {
        let mut stack = UndoStack::default();
        stack.record(entry(1));
        stack.record(entry(2));
        let two = stack.take_undo().expect("2");
        stack.finish_undo(two);
        assert!(stack.can_redo());
        stack.record(entry(9));
        assert!(!stack.can_redo(), "redo is gone once history branches");
        assert_eq!(stack.next_undo_label(), Some("edit 9"));
    }

    #[test]
    fn the_history_is_bounded_and_drops_the_oldest_first() {
        let mut stack = UndoStack::default();
        for n in 0..(UNDO_CAP as u32 + 25) {
            stack.record(entry(n));
        }
        assert_eq!(stack.undo_len(), UNDO_CAP);
        let mut oldest = None;
        while let Some(e) = stack.take_undo() {
            oldest = Some(e.label);
        }
        assert_eq!(
            oldest.as_deref(),
            Some("edit 25"),
            "edits 0..25 were dropped"
        );
    }

    #[test]
    fn failed_steps_go_back_where_they_were_and_clear_forgets_everything() {
        let mut stack = UndoStack::default();
        stack.record(entry(1));
        stack.record(entry(2));
        let two = stack.take_undo().expect("2");
        stack.restore_undo(two);
        assert_eq!(stack.next_undo_label(), Some("edit 2"));
        let two = stack.take_undo().expect("2");
        stack.finish_undo(two);
        let redo = stack.take_redo().expect("redo");
        stack.restore_redo(redo);
        assert!(stack.can_redo());
        stack.clear();
        assert!(!stack.can_undo() && !stack.can_redo());
    }

    #[test]
    fn thumbnail_undo_snapshots_enforce_aggregate_budget_and_preserve_non_thumb_steps() {
        let mut stack = UndoStack::default();
        // Record a non-thumbnail step first; thumbnail eviction must never drop it.
        stack.record(entry(999));

        // Each entry carries 2 * 1.5 MiB = 3 MiB of raw thumbnail bytes (before + after).
        // Recording 12 of them (36 MiB total) must evict the oldest thumbnail entries so
        // retained bytes stay strictly within UNDO_THUMB_BUDGET_BYTES (24 MiB).
        let blob = vec![0xABu8; 1_536 * 1024];
        for n in 0..12u32 {
            let snap = ThumbnailSnapshot {
                uploads_thumb: Some(SavedUploadsThumb {
                    ext: "jpg".to_string(),
                    bytes: blob.clone(),
                }),
                phash: Some(u64::from(n)),
                palettes: Vec::new(),
            };
            stack.record(UndoEntry::new(
                format!("thumb {n}"),
                Edit::Thumbnail(ItemId(n), Box::new(snap.clone())),
                Edit::Thumbnail(ItemId(n), Box::new(snap)),
            ));
            assert!(
                stack.thumbnail_bytes() <= UNDO_THUMB_BUDGET_BYTES,
                "after step {n}, thumbnail bytes {} exceeded budget {}",
                stack.thumbnail_bytes(),
                UNDO_THUMB_BUDGET_BYTES
            );
        }
        assert_eq!(stack.next_undo_label(), Some("thumb 11"));
        let mut labels = Vec::new();
        while let Some(e) = stack.take_undo() {
            labels.push(e.label);
        }
        assert!(
            labels.iter().any(|l| l == "edit 999"),
            "non-thumbnail step must survive thumbnail byte-budget eviction: {labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l == "thumb 0"),
            "oldest thumbnail steps must be evicted: {labels:?}"
        );
    }

    #[test]
    fn thumbnail_undo_deserialization_rejects_oversized_payloads() {
        use base64::Engine as _;
        let oversized = vec![0x42u8; MAX_UNDO_THUMB_BYTES + 1];
        let b64 = base64::engine::general_purpose::STANDARD.encode(&oversized);
        let json = format!(r#"{{"ext":"jpg","bytes":"{b64}"}}"#);
        let err = serde_json::from_str::<SavedUploadsThumb>(&json)
            .expect_err("oversized snapshot must be rejected on deserialize");
        assert!(
            err.to_string().contains("exceeds size limit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn board_items_snapshot_round_trips_through_serde_and_equality() {
        let item = phoenix_core::board::BoardItem {
            id: "bi-1".into(),
            item_id: "EAGLE001".into(),
            x: 12.5,
            y: -40.0,
            width: 320.0,
            height: 240.0,
            z_index: 2,
            flip_h: true,
            grayscale: false,
            rotation_deg: 90.0,
            opacity: 1.0,
            note: Some("pose".into()),
            crop: None,
        };
        let edit = Edit::BoardItems {
            board_id: "board-1".into(),
            items: BoardItemsSnapshot::new(vec![item]),
        };
        let json = serde_json::to_string(&edit).expect("serialize BoardItems");
        let back: Edit = serde_json::from_str(&json).expect("deserialize BoardItems");
        assert_eq!(back, edit);
    }
}
