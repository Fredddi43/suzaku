//! Filter popover, Ctrl-K command palette, mobile pairing modal and Smart Folder editor.
//!
//! The command palette is a crisp, dense desktop launcher (Spotlight / Raycast / Linear scale):
//! one 40 pt query header, a ranked scrolling list of folders, items, tags, Smart Folders and
//! built-in commands, a docked 26 pt keyboard-hints bar, and Close/backdrop dismissal. The filter
//! popover is the compact desktop panel with colour swatches, media types, common extensions,
//! orientation, minimum rating, flags, Include Subfolders, Save as Smart Folder and Reset All.
//! The pairing modal shares the Suzaku Mobile pairing link and the Smart Folder editor names the
//! active filter set and saves it.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
use phoenix_core::MediaKind;
use phoenix_core::{Folder, FolderId, ItemId, TagId, TagPredicate};
#[cfg(test)]
use phoenix_protocol::ItemSummary;
use rune::{
    Align, Color, Cx, El, ImageFilter, Key, KeyEvent, Pixels, ScrollSpec, SurfaceFit, TextEdit, Tx,
    col, el, icon, row, text, text_input,
};

use crate::assets;
use crate::dialogs::Dialog;
use crate::ops::ExportKind;
#[cfg(test)]
use crate::state::OrientationFilter;
use crate::state::{ActiveView, DesktopState, LayoutMode};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_CONTROL, TYPE_CONTROL_MEDIUM, TYPE_META, TYPE_MICRO,
    TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD, rgba,
};

/// Palette panel width in points: a crisp desktop launcher, not a mobile sheet.
const PALETTE_WIDTH: f32 = 540.0;
/// Narrowest the palette panel may shrink to in a very small window.
const PALETTE_MIN_WIDTH: f32 = 280.0;
/// Margin kept between the palette panel and the window edges.
const PALETTE_WINDOW_MARGIN: f32 = 16.0;
/// Result rows visible before the palette's result well scrolls.
const MAX_VISIBLE_RESULTS: usize = 9;
/// Height of one palette result row.
const PALETTE_ROW_HEIGHT: f32 = 34.0;
/// Maximum ranked entries [`rank_palette_matches`] returns.
const MAX_RESULTS: usize = 48;
/// Folders listed for an empty query ("top folders").
const EMPTY_QUERY_FOLDERS: usize = 6;
/// Longest query the field accepts, in Unicode scalar values.
const MAX_QUERY_LEN: usize = 80;

/// Pairing modal width.
const PAIRING_MODAL_WIDTH: f32 = 460.0;
/// Smart Folder editor modal width.
const EDITOR_MODAL_WIDTH: f32 = 420.0;

/// Score bonuses by result kind, so a matching folder edges out an equally-named item.
const KIND_BONUS_FOLDER: i32 = 240;
const KIND_BONUS_ACTION: i32 = 200;
const KIND_BONUS_SMART: i32 = 220;
const KIND_BONUS_TAG: i32 = 160;
const KIND_BONUS_ITEM: i32 = 120;

/// What pressing a palette row does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    /// Jump to a folder at any depth.
    Folder(FolderId),
    /// Jump to an item.
    Item(ItemId),
    /// Filter the library by a tag.
    Tag(TagId),
    /// Apply the Smart Folder at this index of `DesktopState::smart_folders`.
    SmartFolder(usize),
    ToggleTheme,
    ToggleAssistant,
    ToggleInspector,
    ClearFilters,
    ShowUnseen,
    /// Open the duplicate finder.
    OpenDuplicates,
    /// Create a new Reference Moodboard from the current selection.
    NewBoardFromSelection,
    AuditOriginals,
    /// Open the Suzaku Mobile pairing modal.
    PairMobile,
    /// Switch the item-grid layout to one specific mode.
    SetLayout(LayoutMode),
    ToggleCaptions,
    ToggleSubfolders,
    /// Open the image-search panel (pick, drop or paste an image).
    SearchByImage,
    /// Keep the window above every other window.
    ToggleAlwaysOnTop,
    /// Raise main-window opacity by one step (`+10%`).
    WindowOpacityUp,
    /// Lower main-window opacity by one step (`-10%`).
    WindowOpacityDown,
    /// Toggle transient mouse click-through overlay mode.
    ToggleClickThrough,
    /// Open the Smart Folder editor for the active filters.
    SaveSmartFolder,
    /// Toggle native OS fullscreen.
    ToggleFullscreen,
    /// Cycle the item-grid layout: Justified → Grid → Masonry → List → Justified.
    CycleLayout,
    /// Pick files to copy into Suzaku's own library folder (`Ctrl+I`).
    ImportFiles,
    /// Export the selection: the original files, a CSV of metadata, a Markdown catalog.
    ExportFiles,
    ExportCsv,
    ExportMarkdown,
    /// Undo / redo the last desktop edit (`Ctrl+Z` / `Ctrl+Shift+Z`).
    Undo,
    Redo,
    /// Move or add the selection to a folder (`M`).
    QuickMove,
    /// The keyboard cheat sheet (`?`).
    ShowShortcuts,
    OpenTrash,
    RestoreAllTrash,
    EmptyTrash,
    /// Open unified Suzaku Settings (`Ctrl+,`).
    OpenSettings,
    /// Open Settings → Plugins tab.
    OpenPlugins,
    /// Run AI Auto-Tagger on the current selection.
    AutoTagSelection,
    /// Toggle optical Loupe inspection in the Viewer (`Z`).
    ToggleLoupe,
    /// Open the "Sync from another app" list (listed only while the open library was imported
    /// from another app).
    SyncFromApp,
    /// Open the "Import from another app" list.
    ImportFromApp,
    /// Open a random photo of the library in the viewer.
    RandomImage,
    SyncToEagle,
    /// Open the Quick Switcher (`Ctrl+J`).
    OpenQuickSwitcher,
    /// Open the Actions panel (reusable multi-step workflows run on the selection).
    OpenActions,
    /// Open the View & Layout popover (layout, thumbnails, sort, what each tile shows).
    OpenViewLayout,
    /// Search the library for items that look like the selected one.
    FindSimilar,
    /// Non-destructive edits of the image open in the viewer.
    RotateImageCw,
    RotateImageCcw,
    FlipImageHorizontal,
    FlipImageVertical,
    CropImage,
    ResetImageEdits,
    /// Bigger thumbnails: one column fewer.
    GridMoreColumns,
    /// Smaller thumbnails: one column more.
    GridFewerColumns,
    /// Pick a custom thumbnail image for the selected item.
    SetCustomThumbnail,
    /// Reset any custom thumbnail or video cover back to the auto-generated default.
    ResetThumbnail,
}

/// Which flavour of result an entry is (drives badges and tie-breaking).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteEntryKind {
    Folder,
    Item,
    Action,
    Tag,
    SmartFolder,
}

impl PaletteEntryKind {
    fn rank(self) -> u8 {
        match self {
            Self::Action => 0,
            Self::Folder => 1,
            Self::Item => 2,
            Self::SmartFolder => 3,
            Self::Tag => 4,
        }
    }
}

/// One ranked command-palette result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    pub title: String,
    pub subtitle: String,
    pub kind: PaletteEntryKind,
    pub action: PaletteAction,
    /// Higher ranks first. Stable and monotonic across kinds.
    pub score: i32,
}

#[cfg(test)]
impl PaletteEntry {
    fn id_order(&self) -> u32 {
        match self.action {
            PaletteAction::Folder(FolderId(id)) | PaletteAction::Item(ItemId(id)) => id,
            PaletteAction::Tag(TagId(id)) => id,
            PaletteAction::SmartFolder(index) => index as u32,
            _ => 0,
        }
    }
}

/// A built-in command, matched against its title and search keywords.
struct ActionSpec {
    title: &'static str,
    subtitle: &'static str,
    keywords: &'static str,
    action: PaletteAction,
}

const QUICK_ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        title: "Open Duplicates",
        subtitle: "Library",
        keywords: "duplicates duplicate finder same copies dedupe",
        action: PaletteAction::OpenDuplicates,
    },
    ActionSpec {
        title: "Pair Suzaku Mobile",
        subtitle: "Mobile",
        keywords: "pair pairing mobile phone iphone android qr link lan sync",
        action: PaletteAction::PairMobile,
    },
    ActionSpec {
        title: "Save Smart Folder",
        subtitle: "Filter",
        keywords: "save smart folder filter preset current",
        action: PaletteAction::SaveSmartFolder,
    },
    ActionSpec {
        title: "Switch Layout: Justified",
        subtitle: "View",
        keywords: "layout justified rows view mode",
        action: PaletteAction::SetLayout(LayoutMode::Justified),
    },
    ActionSpec {
        title: "Switch Layout: Grid",
        subtitle: "View",
        keywords: "layout grid uniform view mode",
        action: PaletteAction::SetLayout(LayoutMode::Grid),
    },
    ActionSpec {
        title: "Switch Layout: Masonry",
        subtitle: "View",
        keywords: "layout masonry columns view mode",
        action: PaletteAction::SetLayout(LayoutMode::Masonry),
    },
    ActionSpec {
        title: "Switch Layout: List",
        subtitle: "View",
        keywords: "layout list details table view mode",
        action: PaletteAction::SetLayout(LayoutMode::List),
    },
    ActionSpec {
        title: "Toggle Captions",
        subtitle: "View",
        keywords: "captions names filename labels dimensions",
        action: PaletteAction::ToggleCaptions,
    },
    ActionSpec {
        title: "Search by Image",
        subtitle: "Search",
        keywords: "image similar picture reverse photo find like paste drop",
        action: PaletteAction::SearchByImage,
    },
    ActionSpec {
        title: "Toggle Always on Top",
        subtitle: "Window",
        keywords: "always on top pin float above keep window front",
        action: PaletteAction::ToggleAlwaysOnTop,
    },
    ActionSpec {
        title: "Increase Window Opacity",
        subtitle: "Window",
        keywords: "window opacity alpha transparency overlay brighter opaque up",
        action: PaletteAction::WindowOpacityUp,
    },
    ActionSpec {
        title: "Decrease Window Opacity",
        subtitle: "Window",
        keywords: "window opacity alpha transparency overlay dimmer translucent down",
        action: PaletteAction::WindowOpacityDown,
    },
    ActionSpec {
        title: "Toggle Click-Through Overlay",
        subtitle: "Window",
        keywords: "click through passthrough mouse ghost overlay transparent input pureref",
        action: PaletteAction::ToggleClickThrough,
    },
    ActionSpec {
        title: "Include Subfolder Items",
        subtitle: "View",
        keywords: "subfolders include nested descendants children recursive",
        action: PaletteAction::ToggleSubfolders,
    },
    ActionSpec {
        title: "Toggle Dark/Light Theme",
        subtitle: "Appearance",
        keywords: "theme dark light appearance mode",
        action: PaletteAction::ToggleTheme,
    },
    ActionSpec {
        title: "Toggle Assistant",
        subtitle: "Panel",
        keywords: "assistant ai chat drawer panel",
        action: PaletteAction::ToggleAssistant,
    },
    ActionSpec {
        title: "Toggle Inspector",
        subtitle: "Panel",
        keywords: "inspector info metadata panel",
        action: PaletteAction::ToggleInspector,
    },
    ActionSpec {
        title: "Clear Filters",
        subtitle: "Filter",
        keywords: "filter filters clear reset all",
        action: PaletteAction::ClearFilters,
    },
    ActionSpec {
        title: "Show Unseen",
        subtitle: "Filter",
        keywords: "unseen unread new show only",
        action: PaletteAction::ShowUnseen,
    },
    ActionSpec {
        title: "Toggle Fullscreen",
        subtitle: "Window",
        keywords: "fullscreen full screen immersive distraction free",
        action: PaletteAction::ToggleFullscreen,
    },
    ActionSpec {
        title: "Cycle Layout Mode",
        subtitle: "View",
        keywords: "cycle next layout grid masonry list justified view mode",
        action: PaletteAction::CycleLayout,
    },
    ActionSpec {
        title: "Find Missing Originals",
        subtitle: "Library",
        keywords: "audit relink broken files missing originals",
        action: PaletteAction::AuditOriginals,
    },
    ActionSpec {
        title: "Import Files…",
        subtitle: "Library",
        keywords: "import add files images videos copy drop upload ctrl+i",
        action: PaletteAction::ImportFiles,
    },
    ActionSpec {
        title: "Export Files…",
        subtitle: "Export",
        keywords: "export copy originals files selection save folder",
        action: PaletteAction::ExportFiles,
    },
    ActionSpec {
        title: "Export CSV…",
        subtitle: "Export",
        keywords: "export csv spreadsheet metadata selection table",
        action: PaletteAction::ExportCsv,
    },
    ActionSpec {
        title: "Export Markdown…",
        subtitle: "Export",
        keywords: "export markdown catalog notes selection md",
        action: PaletteAction::ExportMarkdown,
    },
    ActionSpec {
        title: "Undo",
        subtitle: "Edit",
        keywords: "undo revert last change edit ctrl+z",
        action: PaletteAction::Undo,
    },
    ActionSpec {
        title: "Redo",
        subtitle: "Edit",
        keywords: "redo again last change edit ctrl+shift+z ctrl+y",
        action: PaletteAction::Redo,
    },
    ActionSpec {
        title: "Move Selection to Folder…",
        subtitle: "Folders",
        keywords: "move add assign quick folder selection file into m",
        action: PaletteAction::QuickMove,
    },
    ActionSpec {
        title: "Keyboard Shortcuts",
        subtitle: "Help",
        keywords: "keyboard shortcuts keys cheat sheet help hotkeys",
        action: PaletteAction::ShowShortcuts,
    },
    ActionSpec {
        title: "Open Trash",
        subtitle: "Library",
        keywords: "trash bin deleted removed restore",
        action: PaletteAction::OpenTrash,
    },
    ActionSpec {
        title: "Restore All from Trash",
        subtitle: "Library",
        keywords: "trash restore all undelete bring back",
        action: PaletteAction::RestoreAllTrash,
    },
    ActionSpec {
        title: "Empty Trash…",
        subtitle: "Library",
        keywords: "trash empty permanently delete purge",
        action: PaletteAction::EmptyTrash,
    },
    ActionSpec {
        title: "Open Settings…",
        subtitle: "Preferences",
        keywords: "settings preferences options wheel loupe mcp auto tag ctrl+,",
        action: PaletteAction::OpenSettings,
    },
    ActionSpec {
        title: "Manage Suzaku Plugins…",
        subtitle: "Extensions",
        keywords: "suzaku plugins extensions addons scripts hooks",
        action: PaletteAction::OpenPlugins,
    },
    ActionSpec {
        title: "Auto-Tag Selection",
        subtitle: "AI",
        keywords: "auto tag ai local wd3 tagger image predictions",
        action: PaletteAction::AutoTagSelection,
    },
    ActionSpec {
        title: "Toggle Viewer Loupe",
        subtitle: "Viewer",
        keywords: "loupe magnifier inspect detail zoom z",
        action: PaletteAction::ToggleLoupe,
    },
    ActionSpec {
        title: "Sync from Another App…",
        subtitle: "Library",
        keywords: "sync eagle library refresh update adopted import new items",
        action: PaletteAction::SyncFromApp,
    },
    ActionSpec {
        title: "Open Random Image",
        subtitle: "Library",
        keywords: "random image photo picture shuffle surprise lucky",
        action: PaletteAction::RandomImage,
    },
    ActionSpec {
        title: "Import from Another App…",
        subtitle: "Library",
        keywords: "import eagle library adopt another app source",
        action: PaletteAction::ImportFromApp,
    },
    ActionSpec {
        title: "Sync to Another App…",
        subtitle: "Library",
        keywords: "sync eagle write back export push library adopted backup",
        action: PaletteAction::SyncToEagle,
    },
    ActionSpec {
        title: "Open Quick Switcher",
        subtitle: "Navigate",
        keywords: "quick switcher switch jump go to folder tag smart folder ctrl+j",
        action: PaletteAction::OpenQuickSwitcher,
    },
    ActionSpec {
        title: "Actions",
        subtitle: "Workflows",
        keywords: "actions workflow macro batch steps run automate multi-step",
        action: PaletteAction::OpenActions,
    },
    ActionSpec {
        title: "View & Layout",
        subtitle: "View",
        keywords: "view layout popover thumbnails sort captions arrangement show options",
        action: PaletteAction::OpenViewLayout,
    },
    ActionSpec {
        title: "Find Similar to Selection",
        subtitle: "Search",
        keywords: "similar like same look alike image search selected item visually",
        action: PaletteAction::FindSimilar,
    },
    ActionSpec {
        title: "More Columns",
        subtitle: "View",
        keywords: "plus add columns smaller thumbnails zoom out ctrl+= ctrl++",
        action: PaletteAction::GridMoreColumns,
    },
    ActionSpec {
        title: "Fewer Columns",
        subtitle: "View",
        keywords: "minus remove columns bigger larger thumbnails zoom in ctrl+-",
        action: PaletteAction::GridFewerColumns,
    },
    ActionSpec {
        title: "Rotate Image Right",
        subtitle: "Viewer",
        keywords: "rotate turn clockwise 90 image edit r",
        action: PaletteAction::RotateImageCw,
    },
    ActionSpec {
        title: "Rotate Image Left",
        subtitle: "Viewer",
        keywords: "rotate turn counter anticlockwise 90 image edit shift+r",
        action: PaletteAction::RotateImageCcw,
    },
    ActionSpec {
        title: "Flip Image Horizontally",
        subtitle: "Viewer",
        keywords: "flip mirror horizontal image edit h",
        action: PaletteAction::FlipImageHorizontal,
    },
    ActionSpec {
        title: "Flip Image Vertically",
        subtitle: "Viewer",
        keywords: "flip mirror vertical upside down image edit shift+h",
        action: PaletteAction::FlipImageVertical,
    },
    ActionSpec {
        title: "Crop Image",
        subtitle: "Viewer",
        keywords: "crop trim cut frame image edit x",
        action: PaletteAction::CropImage,
    },
    ActionSpec {
        title: "Reset Image Edits",
        subtitle: "Viewer",
        keywords: "reset undo revert image edits rotate flip crop original",
        action: PaletteAction::ResetImageEdits,
    },
    ActionSpec {
        title: "Set Custom Thumbnail…",
        subtitle: "Item",
        keywords: "set custom thumbnail cover poster image replace",
        action: PaletteAction::SetCustomThumbnail,
    },
    ActionSpec {
        title: "Reset Thumbnail",
        subtitle: "Item",
        keywords: "reset restore original thumbnail cover poster default clear",
        action: PaletteAction::ResetThumbnail,
    },
    ActionSpec {
        title: "New Board from Selection",
        subtitle: "Moodboard",
        keywords: "moodboard board canvas pureref reference create new",
        action: PaletteAction::NewBoardFromSelection,
    },
];

// ── Ranking ────────────────────────────────────────────────────────────────────────────────

struct FoldedQuickAction {
    index: usize,
    title_folded: String,
    keywords_folded: String,
}

fn folded_quick_actions() -> &'static [FoldedQuickAction] {
    static ACTIONS: OnceLock<Vec<FoldedQuickAction>> = OnceLock::new();
    ACTIONS.get_or_init(|| {
        QUICK_ACTIONS
            .iter()
            .enumerate()
            .map(|(index, spec)| FoldedQuickAction {
                index,
                title_folded: fold_unicode(spec.title),
                keywords_folded: fold_unicode(spec.keywords),
            })
            .collect()
    })
}

/// Rank-ordered candidate used inside a bounded max-heap of size [`MAX_RESULTS`].
/// Smaller in `Ord` means HIGHER priority (better match), so `BinaryHeap::peek()` always holds
/// the current worst candidate in the top-K set and `BinaryHeap::into_sorted_vec()` yields
/// best-first order without sorting all matches.
#[derive(Eq, PartialEq)]
struct RankedCandidate<'a, S> {
    score: i32,
    kind_rank: u8,
    folded_title: &'a str,
    id_order: u32,
    source: S,
}

impl<S: Eq> Ord for RankedCandidate<'_, S> {
    fn cmp(&self, other: &Self) -> Ordering {
        Reverse(self.score)
            .cmp(&Reverse(other.score))
            .then_with(|| self.kind_rank.cmp(&other.kind_rank))
            .then_with(|| self.folded_title.cmp(other.folded_title))
            .then_with(|| self.id_order.cmp(&other.id_order))
    }
}

impl<S: Eq> PartialOrd for RankedCandidate<'_, S> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Inserts `candidate` into `heap`, keeping at most `limit` best candidates.
#[inline]
fn push_bounded_candidate<'a, S: Eq>(
    heap: &mut BinaryHeap<RankedCandidate<'a, S>>,
    candidate: RankedCandidate<'a, S>,
    limit: usize,
) {
    if heap.len() < limit {
        heap.push(candidate);
    } else if let Some(mut worst) = heap.peek_mut()
        && candidate < *worst
    {
        *worst = candidate;
    }
}

/// Floor score required to even tie the current worst entry when the heap is full.
#[inline]
fn min_heap_score<S: Eq>(heap: &BinaryHeap<RankedCandidate<'_, S>>, limit: usize) -> Option<i32> {
    (heap.len() >= limit).then(|| heap.peek().map_or(i32::MIN, |w| w.score))
}

#[derive(Eq, PartialEq)]
struct EmptyFolderCandidate<'a> {
    unpinned: bool,
    folded_name: &'a str,
    id: u32,
    index: usize,
}

impl Ord for EmptyFolderCandidate<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.unpinned
            .cmp(&other.unpinned)
            .then_with(|| self.folded_name.cmp(other.folded_name))
            .then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for EmptyFolderCandidate<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
#[derive(Eq, PartialEq)]
struct OwnedEmptyFolderCandidate {
    unpinned: bool,
    folded_name: String,
    id: u32,
    index: usize,
}

#[cfg(test)]
impl Ord for OwnedEmptyFolderCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.unpinned
            .cmp(&other.unpinned)
            .then_with(|| self.folded_name.cmp(&other.folded_name))
            .then_with(|| self.id.cmp(&other.id))
    }
}

#[cfg(test)]
impl PartialOrd for OwnedEmptyFolderCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(PartialEq, Eq)]
struct FolderIndexKey {
    folder_rev: u64,
    folders_ptr: usize,
    folders_len: usize,
}

struct IndexedFolder {
    id: FolderId,
    pinned: bool,
    folded_name: String,
}

#[derive(PartialEq, Eq)]
struct TagIndexKey {
    tags_rev: u64,
    tags_len: usize,
}

struct IndexedTag {
    id: TagId,
    folded_name: String,
}

#[derive(PartialEq, Eq)]
struct ItemIndexKey {
    store_epoch: u64,
    store_len: usize,
    resident_count: usize,
}

struct IndexedItem {
    id: ItemId,
    name: String,
    ext_upper: String,
    folded_name: String,
}

struct IndexedSmartFolder {
    index: usize,
    name: String,
    folded_name: String,
}

/// Per-thread pre-folded search index invalidated independently per data source when folders,
/// tags, resident items, or Smart Folders change — never invalidated by typing a query.
#[derive(Default)]
struct PaletteSearchIndex {
    folders_key: Option<FolderIndexKey>,
    folders: Vec<IndexedFolder>,
    top_empty_folders: Vec<usize>,
    tags_key: Option<TagIndexKey>,
    tags: Vec<IndexedTag>,
    items_key: Option<ItemIndexKey>,
    items: Vec<IndexedItem>,
    smart_names: Vec<String>,
    smart_folders: Vec<IndexedSmartFolder>,
    #[cfg(test)]
    folder_rebuilds: u64,
    #[cfg(test)]
    tag_rebuilds: u64,
}

impl PaletteSearchIndex {
    fn sync_folders(&mut self, state: &DesktopState) {
        let key = FolderIndexKey {
            folder_rev: state.folder_data_revision,
            folders_ptr: state.folders.as_ptr() as usize,
            folders_len: state.folders.len(),
        };
        if self.folders_key.as_ref() == Some(&key) {
            return;
        }
        self.folders.clear();
        self.folders.reserve(state.folders.len());
        for f in &state.folders {
            self.folders.push(IndexedFolder {
                id: f.id,
                pinned: f.pinned,
                folded_name: fold_unicode(&f.name),
            });
        }
        // Precompute top EMPTY_QUERY_FOLDERS using a bounded heap (O(N) without sorting all folders).
        let mut top: BinaryHeap<EmptyFolderCandidate<'_>> =
            BinaryHeap::with_capacity(EMPTY_QUERY_FOLDERS);
        for (index, f) in self.folders.iter().enumerate() {
            let cand = EmptyFolderCandidate {
                unpinned: !f.pinned,
                folded_name: f.folded_name.as_str(),
                id: f.id.0,
                index,
            };
            if top.len() < EMPTY_QUERY_FOLDERS {
                top.push(cand);
            } else if let Some(mut worst) = top.peek_mut()
                && cand < *worst
            {
                *worst = cand;
            }
        }
        self.top_empty_folders = top.into_sorted_vec().into_iter().map(|c| c.index).collect();
        self.folders_key = Some(key);
        #[cfg(test)]
        {
            self.folder_rebuilds += 1;
        }
    }

    fn sync_tags(&mut self, state: &DesktopState) {
        let key = TagIndexKey {
            tags_rev: state.tags_browser_rev,
            tags_len: state.tag_catalog.len(),
        };
        if self.tags_key.as_ref() == Some(&key) {
            return;
        }
        self.tags.clear();
        self.tags.reserve(state.tag_catalog.len());
        for (id, info) in &state.tag_catalog {
            self.tags.push(IndexedTag {
                id: *id,
                folded_name: fold_unicode(&info.name),
            });
        }
        self.tags_key = Some(key);
        #[cfg(test)]
        {
            self.tag_rebuilds += 1;
        }
    }

    fn sync_items(&mut self, state: &DesktopState, key: ItemIndexKey) {
        if self.items_key.as_ref() == Some(&key) {
            return;
        }
        self.items.clear();
        self.items.reserve(key.resident_count);
        for item in state.store.resident() {
            self.items.push(IndexedItem {
                id: item.id,
                name: item.name.clone(),
                ext_upper: item.ext.to_uppercase(),
                folded_name: fold_unicode(&item.name),
            });
        }
        self.items_key = Some(key);
    }

    fn sync_smart_folders(&mut self, state: &DesktopState) {
        let same = self.smart_names.len() == state.smart_folders.len()
            && self
                .smart_names
                .iter()
                .zip(state.smart_folders.iter())
                .all(|(a, b)| a == &b.name);
        if same {
            return;
        }
        self.smart_names.clear();
        self.smart_folders.clear();
        self.smart_names.reserve(state.smart_folders.len());
        self.smart_folders.reserve(state.smart_folders.len());
        for (index, preset) in state.smart_folders.iter().enumerate() {
            self.smart_names.push(preset.name.clone());
            self.smart_folders.push(IndexedSmartFolder {
                index,
                name: preset.name.clone(),
                folded_name: fold_unicode(&preset.name),
            });
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum IndexedSource {
    Folder(usize),
    SmartFolder(usize),
    Item(usize),
    Tag(usize),
    Action(usize),
}

thread_local! {
    static SEARCH_INDEX: std::cell::RefCell<PaletteSearchIndex> =
        std::cell::RefCell::new(PaletteSearchIndex::default());
}

#[cfg(test)]
fn reset_palette_index_counters() {
    SEARCH_INDEX.with(|cell| {
        let mut idx = cell.borrow_mut();
        *idx = PaletteSearchIndex::default();
    });
}

#[cfg(test)]
fn palette_index_rebuild_counts() -> (u64, u64) {
    SEARCH_INDEX.with(|cell| {
        let idx = cell.borrow();
        (idx.folder_rebuilds, idx.tag_rebuilds)
    })
}

/// Ranks matching folders, items and built-in commands for `query`. See
/// [`rank_palette_entries`] for the full ranking including tags and Smart Folders.
#[cfg(test)]
pub fn rank_palette_matches(
    query: &str,
    folders: &[Folder],
    items: &[ItemSummary],
) -> Vec<PaletteEntry> {
    let items: Vec<&ItemSummary> = items.iter().collect();
    rank_with_extras(query, folders, &items, &[], &[], false)
}

/// Ranks every searchable thing in `state` for its current palette query: folders, window items,
/// tags, Smart Folders and commands.
///
/// Uses a two-tier cache:
/// 1. Result cache keyed by `(query, revisions)` so frame repaints at the same query are O(1).
/// 2. Pre-folded candidate index (`SEARCH_INDEX`) invalidated only when folders/tags/items/Smart
///    Folders change, so each keystroke scans pre-folded strings with bounded top-K selection and
///    zero Unicode re-folding.
pub fn rank_palette_entries(state: &DesktopState) -> Vec<PaletteEntry> {
    #[derive(PartialEq, Eq)]
    struct PaletteCacheKey {
        query: String,
        folder_rev: u64,
        folders_ptr: usize,
        folders_len: usize,
        tags_rev: u64,
        tags_len: usize,
        smart_names: Vec<String>,
        store_epoch: u64,
        store_len: usize,
        resident_count: usize,
        has_eagle: bool,
    }
    thread_local! {
        static CACHE: std::cell::RefCell<Option<(PaletteCacheKey, Vec<PaletteEntry>)>> =
            const { std::cell::RefCell::new(None) };
    }
    let resident_count = state.store.resident().count();
    let store_epoch = state.store.snapshot().epoch;
    let store_len = state.store.len();
    let has_eagle = state.has_adopted_eagle_library();
    let key = PaletteCacheKey {
        query: state.command_palette_query.clone(),
        folder_rev: state.folder_data_revision,
        folders_ptr: state.folders.as_ptr() as usize,
        folders_len: state.folders.len(),
        tags_rev: state.tags_browser_rev,
        tags_len: state.tag_catalog.len(),
        smart_names: state.smart_folders.iter().map(|s| s.name.clone()).collect(),
        store_epoch,
        store_len,
        resident_count,
        has_eagle,
    };
    if let Some(hit) = CACHE.with(|cell| {
        let borrow = cell.borrow();
        borrow
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, entries)| entries.clone())
    }) {
        return hit;
    }

    let entries = SEARCH_INDEX.with(|cell| {
        let mut index = cell.borrow_mut();
        index.sync_folders(state);
        index.sync_smart_folders(state);

        let needle = fold_unicode(state.command_palette_query.trim());
        let actions = folded_quick_actions();

        if needle.is_empty() {
            let mut out =
                Vec::with_capacity(actions.len() + index.smart_folders.len() + EMPTY_QUERY_FOLDERS);
            let mut action_rank = 0i32;
            for spec in QUICK_ACTIONS {
                if !has_eagle
                    && matches!(
                        spec.action,
                        PaletteAction::SyncFromApp | PaletteAction::SyncToEagle
                    )
                {
                    continue;
                }
                out.push(PaletteEntry {
                    title: spec.title.to_string(),
                    subtitle: spec.subtitle.to_string(),
                    kind: PaletteEntryKind::Action,
                    action: spec.action,
                    score: 10_000 - action_rank,
                });
                action_rank += 1;
            }
            for (i, smart) in index.smart_folders.iter().enumerate() {
                out.push(smart_folder_entry(
                    smart.index,
                    &smart.name,
                    9_500 - i as i32,
                ));
            }
            for (i, &folder_idx) in index.top_empty_folders.iter().enumerate() {
                if let Some(folder) = state.folders.get(folder_idx) {
                    out.push(folder_entry(folder, 9_000 - i as i32));
                }
            }
            return out;
        }

        index.sync_tags(state);
        index.sync_items(
            state,
            ItemIndexKey {
                store_epoch,
                store_len,
                resident_count,
            },
        );

        let needle_chars = needle.chars().count() as i32;
        let mut heap: BinaryHeap<RankedCandidate<'_, IndexedSource>> =
            BinaryHeap::with_capacity(MAX_RESULTS);

        // 1. Folders (highest kind bonus — scan first so the top-K floor climbs quickly).
        for (i, folder) in index.folders.iter().enumerate() {
            let bonus = KIND_BONUS_FOLDER + if folder.pinned { 20 } else { 0 };
            let allow_fuzzy =
                min_heap_score(&heap, MAX_RESULTS).is_none_or(|floor| 500 + bonus >= floor);
            if let Some(score) =
                match_score_fast(&folder.folded_name, &needle, needle_chars, allow_fuzzy)
            {
                push_bounded_candidate(
                    &mut heap,
                    RankedCandidate {
                        score: score + bonus,
                        kind_rank: PaletteEntryKind::Folder.rank(),
                        folded_title: folder.folded_name.as_str(),
                        id_order: folder.id.0,
                        source: IndexedSource::Folder(i),
                    },
                    MAX_RESULTS,
                );
            }
        }

        // 2. Smart Folders.
        if min_heap_score(&heap, MAX_RESULTS).is_none_or(|floor| 1_000 + KIND_BONUS_SMART >= floor)
        {
            let allow_fuzzy = min_heap_score(&heap, MAX_RESULTS)
                .is_none_or(|floor| 500 + KIND_BONUS_SMART >= floor);
            for (i, smart) in index.smart_folders.iter().enumerate() {
                if let Some(score) =
                    match_score_fast(&smart.folded_name, &needle, needle_chars, allow_fuzzy)
                {
                    push_bounded_candidate(
                        &mut heap,
                        RankedCandidate {
                            score: score + KIND_BONUS_SMART,
                            kind_rank: PaletteEntryKind::SmartFolder.rank(),
                            folded_title: smart.folded_name.as_str(),
                            id_order: smart.index as u32,
                            source: IndexedSource::SmartFolder(i),
                        },
                        MAX_RESULTS,
                    );
                }
            }
        }

        // 3. Built-in commands (substrings only).
        if min_heap_score(&heap, MAX_RESULTS).is_none_or(|floor| 1_000 + KIND_BONUS_ACTION >= floor)
        {
            for folded_act in actions {
                let spec = &QUICK_ACTIONS[folded_act.index];
                if !has_eagle
                    && matches!(
                        spec.action,
                        PaletteAction::SyncFromApp | PaletteAction::SyncToEagle
                    )
                {
                    continue;
                }
                let title_score =
                    substring_score_with_len(&folded_act.title_folded, &needle, needle_chars);
                let keyword_score = if title_score.is_none() {
                    folded_act
                        .keywords_folded
                        .find(&needle)
                        .map(|pos| 460 - (pos as i32).min(60))
                } else {
                    None
                };
                if let Some(score) = title_score.or(keyword_score) {
                    push_bounded_candidate(
                        &mut heap,
                        RankedCandidate {
                            score: score + KIND_BONUS_ACTION,
                            kind_rank: PaletteEntryKind::Action.rank(),
                            folded_title: folded_act.title_folded.as_str(),
                            id_order: 0,
                            source: IndexedSource::Action(folded_act.index),
                        },
                        MAX_RESULTS,
                    );
                }
            }
        }

        // 4. Tags.
        if min_heap_score(&heap, MAX_RESULTS).is_none_or(|floor| 1_000 + KIND_BONUS_TAG >= floor) {
            for (i, tag) in index.tags.iter().enumerate() {
                let allow_fuzzy = min_heap_score(&heap, MAX_RESULTS)
                    .is_none_or(|floor| 500 + KIND_BONUS_TAG >= floor);
                if let Some(score) =
                    match_score_fast(&tag.folded_name, &needle, needle_chars, allow_fuzzy)
                {
                    push_bounded_candidate(
                        &mut heap,
                        RankedCandidate {
                            score: score + KIND_BONUS_TAG,
                            kind_rank: PaletteEntryKind::Tag.rank(),
                            folded_title: tag.folded_name.as_str(),
                            id_order: tag.id.0,
                            source: IndexedSource::Tag(i),
                        },
                        MAX_RESULTS,
                    );
                }
            }
        }

        // 5. Resident window items.
        if min_heap_score(&heap, MAX_RESULTS).is_none_or(|floor| 1_000 + KIND_BONUS_ITEM >= floor) {
            for (i, item) in index.items.iter().enumerate() {
                let allow_fuzzy = min_heap_score(&heap, MAX_RESULTS)
                    .is_none_or(|floor| 500 + KIND_BONUS_ITEM >= floor);
                if let Some(score) =
                    match_score_fast(&item.folded_name, &needle, needle_chars, allow_fuzzy)
                {
                    push_bounded_candidate(
                        &mut heap,
                        RankedCandidate {
                            score: score + KIND_BONUS_ITEM,
                            kind_rank: PaletteEntryKind::Item.rank(),
                            folded_title: item.folded_name.as_str(),
                            id_order: item.id.0,
                            source: IndexedSource::Item(i),
                        },
                        MAX_RESULTS,
                    );
                }
            }
        }

        heap.into_sorted_vec()
            .into_iter()
            .filter_map(|cand| match cand.source {
                IndexedSource::Folder(i) => {
                    state.folders.get(i).map(|f| folder_entry(f, cand.score))
                }
                IndexedSource::SmartFolder(i) => {
                    let s = &index.smart_folders[i];
                    Some(smart_folder_entry(s.index, &s.name, cand.score))
                }
                IndexedSource::Item(i) => {
                    let it = &index.items[i];
                    Some(PaletteEntry {
                        title: it.name.clone(),
                        subtitle: it.ext_upper.clone(),
                        kind: PaletteEntryKind::Item,
                        action: PaletteAction::Item(it.id),
                        score: cand.score,
                    })
                }
                IndexedSource::Tag(i) => {
                    let tag = &index.tags[i];
                    let name = state
                        .tag_catalog
                        .get(&tag.id)
                        .map(|info| info.name.clone())
                        .unwrap_or_else(|| format!("#{}", tag.id.0));
                    Some(PaletteEntry {
                        title: name,
                        subtitle: "Tag".to_string(),
                        kind: PaletteEntryKind::Tag,
                        action: PaletteAction::Tag(tag.id),
                        score: cand.score,
                    })
                }
                IndexedSource::Action(i) => {
                    let spec = &QUICK_ACTIONS[i];
                    Some(PaletteEntry {
                        title: spec.title.to_string(),
                        subtitle: spec.subtitle.to_string(),
                        kind: PaletteEntryKind::Action,
                        action: spec.action,
                        score: cand.score,
                    })
                }
            })
            .collect()
    });

    CACHE.with(|cell| {
        *cell.borrow_mut() = Some((key, entries.clone()));
    });
    entries
}

/// Matching is case-insensitive and Unicode-aware: names are folded with [`fold_unicode`]
/// (lowercasing, full-width → ASCII, katakana → hiragana) so Japanese names match on their own
/// terms and multi-byte text is never split. Exact matches rank above prefixes, prefixes above
/// infixes, infixes above fuzzy subsequences (folders, items, tags, Smart Folders); commands
/// match their titles and keywords as substrings only. Folders, Smart Folders and commands carry
/// a small kind bonus over items and tags.
///
/// An empty query returns the commands in their stable order, then the Smart Folders, then the
/// top folders (pinned first, then by name).
#[cfg(test)]
fn rank_with_extras(
    query: &str,
    folders: &[Folder],
    items: &[&ItemSummary],
    tags: &[(TagId, String)],
    smart_folders: &[(usize, String)],
    has_eagle: bool,
) -> Vec<PaletteEntry> {
    let needle = fold_unicode(query.trim());
    let actions = folded_quick_actions();

    if needle.is_empty() {
        let mut out = Vec::with_capacity(actions.len() + smart_folders.len() + EMPTY_QUERY_FOLDERS);
        let mut action_rank = 0i32;
        for spec in QUICK_ACTIONS {
            if !has_eagle
                && matches!(
                    spec.action,
                    PaletteAction::SyncFromApp | PaletteAction::SyncToEagle
                )
            {
                continue;
            }
            out.push(PaletteEntry {
                title: spec.title.to_string(),
                subtitle: spec.subtitle.to_string(),
                kind: PaletteEntryKind::Action,
                action: spec.action,
                score: 10_000 - action_rank,
            });
            action_rank += 1;
        }
        for (i, (index, name)) in smart_folders.iter().enumerate() {
            out.push(smart_folder_entry(*index, name, 9_500 - i as i32));
        }
        // Bounded top-K selection keeping only the best EMPTY_QUERY_FOLDERS without sorting all
        // folders or folding unpinned folders once EMPTY_QUERY_FOLDERS pinned folders exist.
        let mut top: BinaryHeap<OwnedEmptyFolderCandidate> =
            BinaryHeap::with_capacity(EMPTY_QUERY_FOLDERS);
        for (index, folder) in folders.iter().enumerate() {
            let unpinned = !folder.pinned;
            if top.len() == EMPTY_QUERY_FOLDERS
                && unpinned
                && top.peek().is_some_and(|w| !w.unpinned)
            {
                continue;
            }
            let cand = OwnedEmptyFolderCandidate {
                unpinned,
                folded_name: fold_unicode(&folder.name),
                id: folder.id.0,
                index,
            };
            if top.len() < EMPTY_QUERY_FOLDERS {
                top.push(cand);
            } else if let Some(mut worst) = top.peek_mut()
                && cand < *worst
            {
                *worst = cand;
            }
        }
        for (i, cand) in top.into_sorted_vec().into_iter().enumerate() {
            out.push(folder_entry(&folders[cand.index], 9_000 - i as i32));
        }
        return out;
    }

    #[derive(Eq, PartialEq)]
    struct OwnedCandidate {
        score: i32,
        kind_rank: u8,
        folded_title: String,
        id_order: u32,
        source: IndexedSource,
    }
    impl Ord for OwnedCandidate {
        fn cmp(&self, other: &Self) -> Ordering {
            Reverse(self.score)
                .cmp(&Reverse(other.score))
                .then_with(|| self.kind_rank.cmp(&other.kind_rank))
                .then_with(|| self.folded_title.cmp(&other.folded_title))
                .then_with(|| self.id_order.cmp(&other.id_order))
        }
    }
    impl PartialOrd for OwnedCandidate {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }
    let push_owned = |heap: &mut BinaryHeap<OwnedCandidate>, cand: OwnedCandidate| {
        if heap.len() < MAX_RESULTS {
            heap.push(cand);
        } else if let Some(mut worst) = heap.peek_mut()
            && cand < *worst
        {
            *worst = cand;
        }
    };
    let floor_of = |heap: &BinaryHeap<OwnedCandidate>| -> Option<i32> {
        (heap.len() >= MAX_RESULTS).then(|| heap.peek().map_or(i32::MIN, |w| w.score))
    };

    let needle_chars = needle.chars().count() as i32;
    let mut heap: BinaryHeap<OwnedCandidate> = BinaryHeap::with_capacity(MAX_RESULTS);

    for (i, folder) in folders.iter().enumerate() {
        let bonus = KIND_BONUS_FOLDER + if folder.pinned { 20 } else { 0 };
        let allow_fuzzy = floor_of(&heap).is_none_or(|f| 500 + bonus >= f);
        let folded = fold_unicode(&folder.name);
        if let Some(score) = match_score_fast(&folded, &needle, needle_chars, allow_fuzzy) {
            push_owned(
                &mut heap,
                OwnedCandidate {
                    score: score + bonus,
                    kind_rank: PaletteEntryKind::Folder.rank(),
                    folded_title: folded,
                    id_order: folder.id.0,
                    source: IndexedSource::Folder(i),
                },
            );
        }
    }
    if floor_of(&heap).is_none_or(|f| 1_000 + KIND_BONUS_SMART >= f) {
        let allow_fuzzy = floor_of(&heap).is_none_or(|f| 500 + KIND_BONUS_SMART >= f);
        for (i, (index, name)) in smart_folders.iter().enumerate() {
            let folded = fold_unicode(name);
            if let Some(score) = match_score_fast(&folded, &needle, needle_chars, allow_fuzzy) {
                push_owned(
                    &mut heap,
                    OwnedCandidate {
                        score: score + KIND_BONUS_SMART,
                        kind_rank: PaletteEntryKind::SmartFolder.rank(),
                        folded_title: folded,
                        id_order: *index as u32,
                        source: IndexedSource::SmartFolder(i),
                    },
                );
            }
        }
    }
    if floor_of(&heap).is_none_or(|f| 1_000 + KIND_BONUS_ACTION >= f) {
        for folded_act in actions {
            let spec = &QUICK_ACTIONS[folded_act.index];
            if !has_eagle
                && matches!(
                    spec.action,
                    PaletteAction::SyncFromApp | PaletteAction::SyncToEagle
                )
            {
                continue;
            }
            let title_score =
                substring_score_with_len(&folded_act.title_folded, &needle, needle_chars);
            let keyword_score = if title_score.is_none() {
                folded_act
                    .keywords_folded
                    .find(&needle)
                    .map(|pos| 460 - (pos as i32).min(60))
            } else {
                None
            };
            if let Some(score) = title_score.or(keyword_score) {
                push_owned(
                    &mut heap,
                    OwnedCandidate {
                        score: score + KIND_BONUS_ACTION,
                        kind_rank: PaletteEntryKind::Action.rank(),
                        folded_title: folded_act.title_folded.clone(),
                        id_order: 0,
                        source: IndexedSource::Action(folded_act.index),
                    },
                );
            }
        }
    }
    if floor_of(&heap).is_none_or(|f| 1_000 + KIND_BONUS_TAG >= f) {
        for (i, (tag_id, name)) in tags.iter().enumerate() {
            let allow_fuzzy = floor_of(&heap).is_none_or(|f| 500 + KIND_BONUS_TAG >= f);
            let folded = fold_unicode(name);
            if let Some(score) = match_score_fast(&folded, &needle, needle_chars, allow_fuzzy) {
                push_owned(
                    &mut heap,
                    OwnedCandidate {
                        score: score + KIND_BONUS_TAG,
                        kind_rank: PaletteEntryKind::Tag.rank(),
                        folded_title: folded,
                        id_order: tag_id.0,
                        source: IndexedSource::Tag(i),
                    },
                );
            }
        }
    }
    if floor_of(&heap).is_none_or(|f| 1_000 + KIND_BONUS_ITEM >= f) {
        for (i, item) in items.iter().enumerate() {
            let allow_fuzzy = floor_of(&heap).is_none_or(|f| 500 + KIND_BONUS_ITEM >= f);
            let folded = fold_unicode(&item.name);
            if let Some(score) = match_score_fast(&folded, &needle, needle_chars, allow_fuzzy) {
                push_owned(
                    &mut heap,
                    OwnedCandidate {
                        score: score + KIND_BONUS_ITEM,
                        kind_rank: PaletteEntryKind::Item.rank(),
                        folded_title: folded,
                        id_order: item.id.0,
                        source: IndexedSource::Item(i),
                    },
                );
            }
        }
    }

    heap.into_sorted_vec()
        .into_iter()
        .map(|cand| match cand.source {
            IndexedSource::Folder(i) => folder_entry(&folders[i], cand.score),
            IndexedSource::SmartFolder(i) => {
                let (index, name) = &smart_folders[i];
                smart_folder_entry(*index, name, cand.score)
            }
            IndexedSource::Item(i) => {
                let item = items[i];
                PaletteEntry {
                    title: item.name.clone(),
                    subtitle: item.ext.to_uppercase(),
                    kind: PaletteEntryKind::Item,
                    action: PaletteAction::Item(item.id),
                    score: cand.score,
                }
            }
            IndexedSource::Tag(i) => {
                let (tag_id, name) = &tags[i];
                PaletteEntry {
                    title: name.clone(),
                    subtitle: "Tag".to_string(),
                    kind: PaletteEntryKind::Tag,
                    action: PaletteAction::Tag(*tag_id),
                    score: cand.score,
                }
            }
            IndexedSource::Action(i) => {
                let spec = &QUICK_ACTIONS[i];
                PaletteEntry {
                    title: spec.title.to_string(),
                    subtitle: spec.subtitle.to_string(),
                    kind: PaletteEntryKind::Action,
                    action: spec.action,
                    score: cand.score,
                }
            }
        })
        .collect()
}

fn smart_folder_entry(index: usize, name: &str, score: i32) -> PaletteEntry {
    PaletteEntry {
        title: name.to_string(),
        subtitle: "Smart Folder".to_string(),
        kind: PaletteEntryKind::SmartFolder,
        action: PaletteAction::SmartFolder(index),
        score,
    }
}

fn folder_entry(folder: &Folder, score: i32) -> PaletteEntry {
    // The leading folder icon already says this is a folder, so the subtitle only carries the size.
    let subtitle = if folder.item_count == 1 {
        "1 item".to_string()
    } else {
        format!("{} items", folder.item_count)
    };
    PaletteEntry {
        title: folder.name.clone(),
        subtitle,
        kind: PaletteEntryKind::Folder,
        action: PaletteAction::Folder(folder.id),
        score,
    }
}

/// Scores one folded haystack against a folded, non-empty needle: exact, prefix and infix
/// matches only, or `None`.
fn substring_score_with_len(haystack: &str, needle: &str, needle_chars: i32) -> Option<i32> {
    if haystack.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    if haystack == needle {
        return Some(1_000);
    }
    let pos = haystack.find(needle)?;
    if pos == 0 {
        let hay_chars = if haystack.is_ascii() {
            haystack.len() as i32
        } else {
            haystack.chars().count() as i32
        };
        let extra = hay_chars - needle_chars;
        return Some(900 - extra.min(80));
    }
    let prefix = &haystack[..pos];
    let pos_chars = if haystack.is_ascii() {
        pos as i32
    } else {
        prefix.chars().count() as i32
    };
    let boundary = prefix
        .chars()
        .next_back()
        .is_some_and(|c| c.is_whitespace() || matches!(c, '-' | '_' | '/' | '·' | '・'));
    let bonus = if boundary { 40 } else { 0 };
    // At most 800, so any prefix match (>= 820) still outranks an infix one.
    Some(760 - pos_chars.min(120) + bonus)
}

#[inline]
fn match_score_fast(
    haystack: &str,
    needle: &str,
    needle_chars: i32,
    allow_fuzzy: bool,
) -> Option<i32> {
    substring_score_with_len(haystack, needle, needle_chars).or_else(|| {
        if allow_fuzzy {
            fuzzy_score(haystack, needle).map(|s| s.max(300))
        } else {
            None
        }
    })
}

/// [`substring_score_with_len`], falling back to a fuzzy subsequence match.
pub(crate) fn match_score(haystack: &str, needle: &str) -> Option<i32> {
    let needle_chars = needle.chars().count() as i32;
    match_score_fast(haystack, needle, needle_chars, true)
}

/// Scores a subsequence match directly over `&str` char iterators (zero heap allocations),
/// rewarding compact runs.
fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    if haystack.len() < needle.len() {
        return None;
    }
    let mut hay_chars = haystack.chars().enumerate();
    let mut first = None;
    let mut last = 0usize;
    let mut matched = 0usize;
    for needle_char in needle.chars() {
        let (pos, _) = hay_chars.find(|&(_, c)| c == needle_char)?;
        first.get_or_insert(pos);
        last = pos;
        matched += 1;
    }
    if matched == 0 {
        return None;
    }
    let span = last - first.unwrap_or(0) + 1;
    let spread = span.saturating_sub(matched) as i32;
    Some(500 - spread.min(180))
}

/// Folds text for matching: lowercases, maps full-width forms to ASCII and katakana to
/// hiragana. Leaves kanji, Latin diacritics and kana within their own classes intact, so
/// byte offsets are only ever used through `str` APIs.
pub(crate) fn fold_unicode(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
            '\u{3000}' => ' ',
            // Katakana letters fold onto their hiragana counterparts.
            '\u{30A1}'..='\u{30F6}' => char::from_u32(ch as u32 - 0x60).unwrap_or(ch),
            _ => ch,
        };
        for lower in mapped.to_lowercase() {
            out.push(lower);
        }
    }
    out
}

// ── Actions ────────────────────────────────────────────────────────────────────────────────

/// Applies a palette row's action and closes the palette.
pub fn apply_palette_action(state: &mut DesktopState, action: PaletteAction) {
    match action {
        PaletteAction::Folder(id) => state.open_folder_generic(id),
        PaletteAction::Item(id) => {
            state.cancel_board_crop();
            state.select_single(id);
            state.active_view = ActiveView::AllItems;
        }
        PaletteAction::Tag(tag_id) => {
            state.cancel_board_crop();
            state.filter.tags = vec![TagPredicate::Has(tag_id)];
            state.active_view = ActiveView::AllItems;
            state.active_folder = None;
            let name = state
                .tag_catalog
                .get(&tag_id)
                .map(|info| info.name.clone())
                .unwrap_or_else(|| format!("#{}", tag_id.0));
            reset_live_query(state);
            state.status_toast = Some(format!("Filtering by tag “{name}”"));
        }
        PaletteAction::SmartFolder(index) => {
            if let Some(id) = state.smart_folders.get(index).map(|p| p.id.clone()) {
                state.apply_smart_folder(&id);
            }
        }
        PaletteAction::ToggleTheme => state.toggle_theme(),
        PaletteAction::ToggleAssistant => state.toggle_assistant(),
        PaletteAction::ToggleInspector => state.toggle_inspector(),
        PaletteAction::OpenDuplicates => state.open_duplicates_view(),
        PaletteAction::NewBoardFromSelection => {
            let ids = state.selection_ids();
            state.open_create_board(ids);
        }
        PaletteAction::AuditOriginals => state.find_missing_originals(),
        PaletteAction::PairMobile => state.open_pairing_modal(),
        PaletteAction::SetLayout(mode) => state.layout_mode = mode,
        PaletteAction::ToggleCaptions => state.show_captions = !state.show_captions,
        PaletteAction::ToggleSubfolders => {
            state.include_subfolders = !state.include_subfolders;
            reset_live_query(state);
        }
        PaletteAction::SaveSmartFolder => open_smart_folder_editor(state),
        PaletteAction::SearchByImage => {
            state.command_palette_open = false;
            state.filter_ui.menu = None;
            state.toggle_header_menu(crate::header_menus::HeaderMenu::ImageSearch);
        }
        PaletteAction::ToggleAlwaysOnTop => {
            let next = !state.prefs.always_on_top;
            state.set_always_on_top(next);
        }
        PaletteAction::WindowOpacityUp => {
            state.step_window_opacity(crate::window_pin::OPACITY_STEP);
        }
        PaletteAction::WindowOpacityDown => {
            state.step_window_opacity(-crate::window_pin::OPACITY_STEP);
        }
        PaletteAction::ToggleClickThrough => {
            let next = !state.click_through;
            state.set_click_through(next);
        }
        PaletteAction::ToggleFullscreen => {
            state.viewer_fullscreen = !state.viewer_fullscreen;
        }
        PaletteAction::CycleLayout => {
            state.layout_mode = match state.layout_mode {
                LayoutMode::Justified => LayoutMode::Grid,
                LayoutMode::Grid => LayoutMode::Masonry,
                LayoutMode::Masonry => LayoutMode::List,
                LayoutMode::List => LayoutMode::Justified,
            };
        }
        PaletteAction::ClearFilters => {
            state.clear_all_filters();
        }
        PaletteAction::ShowUnseen => {
            state.filter.unseen_only = true;
            reset_live_query(state);
        }
        // Without a window handle these fall back to the dialogs that need none.
        PaletteAction::ImportFiles => state.open_dialog(Dialog::ImportPaths),
        PaletteAction::ExportFiles | PaletteAction::ExportCsv | PaletteAction::ExportMarkdown => {
            if state.selection_count() == 0 {
                state.status_toast = Some("Select items to export".to_string());
            } else {
                state.open_dialog(Dialog::Export);
            }
        }
        PaletteAction::Undo => {
            state.undo_last_edit();
        }
        PaletteAction::Redo => {
            state.redo_last_edit();
        }
        PaletteAction::QuickMove => state.open_quick_move(),
        PaletteAction::ShowShortcuts => state.open_dialog(Dialog::Shortcuts),
        PaletteAction::OpenTrash => crate::sidebar::open_trash(state),
        PaletteAction::RestoreAllTrash => {
            if state.trash_count == 0 {
                state.status_toast = Some("The Trash is empty".to_string());
            } else if !state.reject_if_item_edit_blocked("restore from the Trash") {
                state.restore_all_from_trash();
            }
        }
        PaletteAction::EmptyTrash => {
            if state.trash_count == 0 {
                state.status_toast = Some("The Trash is empty".to_string());
            } else {
                state.open_dialog(Dialog::EmptyTrash);
            }
        }
        PaletteAction::OpenSettings => state.open_settings(crate::state::SettingsTab::General),
        PaletteAction::OpenPlugins => state.open_settings(crate::state::SettingsTab::Plugins),
        PaletteAction::AutoTagSelection => {
            let ids: Vec<ItemId> = if !state.multi_selection.is_empty() {
                state.multi_selection.iter().copied().collect()
            } else {
                state.selected_item.into_iter().collect()
            };
            state.trigger_auto_tag(&ids);
        }
        PaletteAction::SyncFromApp => state.open_dialog(Dialog::SyncSources),
        PaletteAction::ImportFromApp => state.open_dialog(Dialog::ImportSources),
        PaletteAction::RandomImage => {
            state.command_palette_open = false;
            crate::sidebar::open_random_image(state);
        }
        PaletteAction::SyncToEagle => state.open_dialog(Dialog::SyncDestinations),
        PaletteAction::OpenQuickSwitcher => {
            state.command_palette_open = false;
            state.open_quick_switcher(crate::quick_switcher::SwitcherTab::Folders);
            return;
        }
        PaletteAction::OpenActions => state.open_actions_panel(),
        PaletteAction::OpenViewLayout => {
            state.command_palette_open = false;
            if state.filter_ui.menu != Some(crate::header_menus::HeaderMenu::View) {
                state.toggle_header_menu(crate::header_menus::HeaderMenu::View);
            }
            return;
        }
        PaletteAction::FindSimilar => {
            state.command_palette_open = false;
            match state.selected_item {
                Some(id) => state.start_image_search(crate::image_search::ImageSource::Item(id)),
                None => {
                    state.status_toast = Some("Select an item to find similar ones".to_string());
                }
            }
            return;
        }
        PaletteAction::GridMoreColumns => crate::header::zoom_columns(state, true),
        PaletteAction::GridFewerColumns => crate::header::zoom_columns(state, false),
        PaletteAction::RotateImageCw
        | PaletteAction::RotateImageCcw
        | PaletteAction::FlipImageHorizontal
        | PaletteAction::FlipImageVertical
        | PaletteAction::CropImage
        | PaletteAction::ResetImageEdits => {
            state.command_palette_open = false;
            if !state.can_edit_viewer_image() {
                state.status_toast =
                    Some("Open an image in the viewer to rotate, flip or crop it".to_string());
                return;
            }
            match action {
                PaletteAction::RotateImageCw => state.edit_rotate_cw(),
                PaletteAction::RotateImageCcw => state.edit_rotate_ccw(),
                PaletteAction::FlipImageHorizontal => state.edit_flip_horizontal(),
                PaletteAction::FlipImageVertical => state.edit_flip_vertical(),
                PaletteAction::CropImage => state.crop_active_image(),
                _ => state.edit_reset(),
            };
            return;
        }
        PaletteAction::ToggleLoupe => {
            if !state.viewer_open && state.selected_item.is_some() {
                state.viewer_open = true;
            }
            if state.viewer_open {
                state.viewer_loupe_active = !state.viewer_loupe_active;
            }
        }
        PaletteAction::SetCustomThumbnail => {
            if state.reject_if_in_trash_view("set a custom thumbnail") {
                state.command_palette_open = false;
                return;
            }
            if let Some(id) = state.selected_item {
                let _ = state.reject_if_item_locked(id, "set a custom thumbnail");
            } else {
                state.status_toast = Some("Select an item to set a custom thumbnail".to_string());
            }
        }
        PaletteAction::ResetThumbnail => {
            state.command_palette_open = false;
            match state.selected_item {
                Some(id) => state.reset_custom_thumbnail(id),
                None => {
                    state.status_toast = Some("Select an item to reset its thumbnail".to_string());
                }
            }
            return;
        }
    }
    state.command_palette_open = false;
}

/// Re-runs the active SQLite query, so a filter, orientation or folder change is reflected
/// immediately across the continuous list.
fn reset_live_query(state: &mut DesktopState) {
    state.refresh_live_query();
}

/// Opens the Smart Folder editor with a fresh draft seeded from the active filter strip.
fn open_smart_folder_editor(state: &mut DesktopState) {
    state.open_new_smart_folder_editor();
}

/// [`apply_palette_action`] plus the OS-window side effects an action needs: a fullscreen
/// toggle must also tell the platform window, which only a [`Tx`] can do.
pub(crate) fn run_palette_action(state: &mut DesktopState, action: PaletteAction, tx: &mut Tx) {
    // Import and export open the OS file dialogs, which only a window handle can do.
    let file_action = match action {
        PaletteAction::ImportFiles => Some(None),
        PaletteAction::ExportFiles => Some(Some(ExportKind::Files)),
        PaletteAction::ExportCsv => Some(Some(ExportKind::Csv)),
        PaletteAction::ExportMarkdown => Some(Some(ExportKind::Markdown)),
        _ => None,
    };
    if let Some(kind) = file_action {
        state.command_palette_open = false;
        match kind {
            None => {
                if !state.reject_if_read_only("import files") {
                    state.begin_import(tx);
                }
            }
            Some(kind) => state.begin_export(kind, tx),
        }
        return;
    }
    if action == PaletteAction::SetCustomThumbnail {
        state.command_palette_open = false;
        match state.selected_item {
            Some(id) => state.pick_custom_thumbnail(id, tx),
            None => {
                state.status_toast = Some("Select an item to set a custom thumbnail".to_string());
            }
        }
        return;
    }
    let was_fullscreen = state.viewer_fullscreen;
    apply_palette_action(state, action);
    if action == PaletteAction::ToggleFullscreen {
        // The action flipped the flag, so it names the window state to ask for.
        crate::window_pin::set_full_screen(tx, state.viewer_fullscreen);
    } else if state.viewer_fullscreen != was_fullscreen {
        crate::window_pin::set_full_screen(tx, state.viewer_fullscreen);
    }
}

/// The currently highlighted entry for `state`'s query, clamped to the ranked list.
fn selected_match(state: &DesktopState) -> Option<PaletteEntry> {
    let matches = rank_palette_entries(state);
    if matches.is_empty() {
        return None;
    }
    let idx = state.palette_selected.min(matches.len() - 1);
    matches.into_iter().nth(idx)
}

/// Keyboard handling for the palette query field: Up/Down moves selection, Enter runs it, and
/// Escape closes.
fn palette_field_key(state: &mut DesktopState, ev: &KeyEvent, tx: &mut rune::Tx) -> bool {
    // App code may have replaced the query since the last frame; fold it into the bound model
    // before the edit so the caret and text cannot drift apart.
    if state.command_palette_edit.text != state.command_palette_query {
        let query = state.command_palette_query.clone();
        state.command_palette_edit.replace_text(query);
    }
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return false;
    }
    match &ev.key {
        Key::Escape => {
            state.command_palette_open = false;
            true
        }
        Key::Down => {
            let count = rank_palette_entries(state).len();
            if count > 0 {
                state.palette_selected = (state.palette_selected + 1) % count;
            }
            true
        }
        Key::Up => {
            let count = rank_palette_entries(state).len();
            if count > 0 {
                state.palette_selected = state.palette_selected.checked_sub(1).unwrap_or(count - 1);
            }
            true
        }
        Key::Enter => {
            if let Some(entry) = selected_match(state) {
                run_palette_action(state, entry.action, tx);
            }
            true
        }
        _ => false,
    }
}

// ── Command palette ────────────────────────────────────────────────────────────────────────

/// Ctrl-K native desktop command palette overlay.
pub fn command_palette_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    // Clamp the modal to the window so a narrow window never overflows the scrim.
    let (window_w, _) = cx.window_size();
    let width = (window_w - 2.0 * PALETTE_WINDOW_MARGIN).clamp(PALETTE_MIN_WIDTH, PALETTE_WIDTH);

    col()
        .key("command-palette")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(scrim(theme))
        .backdrop_blur(MODAL_BACKDROP_BLUR)
        // Raised above the shell's own raised chrome (set-grid count pills, nav pill), so no
        // cover badge can paint through the modal rows.
        .raise()
        .child(palette_panel(state, theme, width))
}

fn palette_panel(state: &DesktopState, theme: &PhoenixTheme, width: f32) -> El {
    // No panel padding: the header, results well and footer are full-bleed sections, each
    // carrying its own inset and hairline. That is what keeps a native launcher dense.
    col()
        .key("command-palette-panel")
        .w(width)
        .max_w(width)
        .fill(theme.surface_elevated)
        .border(1.0, theme.border)
        .radius(ui::RADIUS_MODAL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_MODAL)
        .shadow(12.0, 40.0, shadow_color(theme))
        .transition(rune::Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .modal(true, |s: &mut DesktopState| {
            s.command_palette_open = false;
        })
        .on_escape(|s: &mut DesktopState, _tx| {
            s.command_palette_open = false;
        })
        .child(palette_field(state, theme))
        .child(palette_results(state, theme))
        .child(palette_footer(theme))
}

fn palette_field(state: &DesktopState, theme: &PhoenixTheme) -> El {
    // The query is a real single-line text field bound to `command_palette_edit` in
    // `DesktopState`. The runtime applies typing, Backspace, paste, cut and select-all to that
    // model; `on_input_change` mirrors the text back into `command_palette_query`, so the
    // ranked list below (and Enter's top result) immediately follows a paste or edit.
    let edit = &state.command_palette_edit;

    // One flush 40 pt header row: leading search glyph, the query field, and an Esc keycap.
    // A single bottom hairline separates it from the results well, so no nested card is drawn.
    row()
        .key("palette-input-wrap")
        .w_full()
        .h(40.0)
        .px(14.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(icon(&assets::SEARCH, ui::ICON_TOOL).color(theme.accent))
        .child(
            // A fixed-height field with its line centred in the content box: the placeholder
            // and typed text sit on the row's optical centre line instead of hugging the top.
            text_input(edit, ui::TYPE_SEARCH)
                .key("palette-input")
                .single_line()
                .max_len(MAX_QUERY_LEN)
                .h(28.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .autofocus()
                .label("Search folders, items, tags, Smart Folders and commands")
                .placeholder(
                    "Search folders, items, tags, or commands…",
                    theme.text_tertiary,
                )
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(|s: &mut DesktopState| &mut s.command_palette_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.command_palette_query
                        .clone_from(&s.command_palette_edit.text);
                    s.palette_selected = 0;
                })
                .on_input_key(palette_field_key),
        )
        .child(
            // A native keycap close affordance, flush right in the header with breathing room.
            el().key("palette-close")
                .role("button")
                .label("Close command palette")
                .focusable(true)
                .h(22.0)
                .px(6.0)
                .radius(4.0)
                .center()
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .child(
                    text("Esc")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                )
                .on_press(|s: &mut DesktopState| s.command_palette_open = false),
        )
}

fn palette_results(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let matches = rank_palette_entries(state);

    if matches.is_empty() {
        return col()
            .key("palette-results")
            .w_full()
            .padding(6.0)
            .py(16.0)
            .center()
            .child(
                text("No matches")
                    .font(TYPE_META)
                    .color(theme.text_secondary),
            );
    }

    // The well shows `MAX_VISIBLE_RESULTS` rows and scrolls the rest, so commands, Smart
    // Folders and folders are all reachable without typing.
    let well_height = MAX_VISIBLE_RESULTS as f32 * (PALETTE_ROW_HEIGHT + 2.0) + 10.0;
    let selected = state.palette_selected.min(matches.len().saturating_sub(1));
    col()
        .key("palette-results")
        .w_full()
        .max_h(well_height)
        .padding(6.0)
        .gap(2.0)
        .scroll(ScrollSpec::default())
        .children(
            matches
                .iter()
                .enumerate()
                .map(|(i, entry)| palette_row(entry, i, i == selected, theme)),
        )
}

fn palette_row(entry: &PaletteEntry, index: usize, active: bool, theme: &PhoenixTheme) -> El {
    let action = entry.action;
    let mut row_el = row()
        .key(format!("palette-result-{index}"))
        .w_full()
        .h(PALETTE_ROW_HEIGHT)
        .px(8.0)
        .gap(ui::GAP_ROW)
        .radius(ui::RADIUS_SMALL)
        .center_y()
        .fill(if active {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if active {
            theme.selrow
        } else {
            hover_chip(theme)
        })
        .focusable(true)
        .role("button")
        .label(format!("{} — {}", entry.title, entry.subtitle))
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(move |s: &mut DesktopState, tx: &mut Tx| {
            run_palette_action(s, action, tx);
        })
        .on_key(move |s: &mut DesktopState, ev: &KeyEvent, tx| {
            if ev.key == Key::Enter {
                run_palette_action(s, action, tx);
                true
            } else {
                false
            }
        })
        .child(
            icon(entry_icon(entry.action), ui::ICON_ROW).color(if active {
                theme.text_primary
            } else {
                theme.text_tertiary
            }),
        )
        .child(
            text(entry.title.clone())
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary)
                .truncate(),
        )
        .child(el().grow(1.0))
        .child(
            // Muted kind/count tag, right-aligned against the row edge.
            text(entry.subtitle.clone())
                .font(TYPE_MICRO)
                .color(if active {
                    theme.text_secondary
                } else {
                    theme.text_tertiary
                })
                .truncate(),
        );
    if active {
        row_el = row_el.child(
            el().key("palette-result-0-key")
                .size(18.0, 18.0)
                .radius(4.0)
                .center()
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text("↵")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                ),
        );
    }
    row_el
}

/// The leading glyph for a palette row, so each result reads as a kind at a glance.
fn entry_icon(action: PaletteAction) -> &'static rune::Icon {
    match action {
        PaletteAction::Folder(_) => &assets::FOLDER_SIMPLE,
        PaletteAction::Item(_) => &assets::IMAGE_OUTLINE,
        PaletteAction::Tag(_) => &assets::TAG_ICON,
        PaletteAction::SmartFolder(_) | PaletteAction::SaveSmartFolder => &assets::SMART_FOLDER,
        PaletteAction::ToggleTheme => &assets::SUN_MOON,
        PaletteAction::ToggleAssistant => &assets::CHAT_PANEL,
        PaletteAction::ToggleInspector => &assets::SIDEBAR_RIGHT,
        PaletteAction::ClearFilters => &assets::SLIDERS,
        PaletteAction::ShowUnseen => &assets::EYE_DOT,
        PaletteAction::OpenDuplicates => &assets::DUPLICATES,
        PaletteAction::NewBoardFromSelection => &assets::SQUARES_FOUR,
        PaletteAction::AuditOriginals => &assets::REFRESH,
        PaletteAction::PairMobile => &assets::MOBILE_PAIR,
        PaletteAction::SetLayout(LayoutMode::Justified) => &assets::JUSTIFIED_VIEW,
        PaletteAction::SetLayout(LayoutMode::Grid) => &assets::GRID_LAYOUT,
        PaletteAction::SetLayout(LayoutMode::Masonry) => &assets::MASONRY_LAYOUT,
        PaletteAction::SetLayout(LayoutMode::List) => &assets::LIST_LAYOUT,
        PaletteAction::ToggleCaptions => &assets::CAPTIONS,
        PaletteAction::ToggleSubfolders => &assets::SUBFOLDERS,
        PaletteAction::SearchByImage => &crate::filter_ui::IMAGE_SEARCH,
        PaletteAction::ToggleAlwaysOnTop => &crate::filter_ui::PIN_TOP,
        PaletteAction::WindowOpacityUp => &assets::PLUS,
        PaletteAction::WindowOpacityDown => &assets::MINUS,
        PaletteAction::ToggleClickThrough => &assets::CURSOR_ARROW,
        PaletteAction::ToggleFullscreen => &assets::FULLSCREEN_ENTER,
        PaletteAction::CycleLayout => &assets::GRID_LAYOUT,
        PaletteAction::ImportFiles => &assets::IMPORT,
        PaletteAction::ExportFiles | PaletteAction::ExportCsv | PaletteAction::ExportMarkdown => {
            &assets::EXPORT
        }
        PaletteAction::Undo | PaletteAction::Redo => &assets::UNDO,
        PaletteAction::QuickMove => &assets::FOLDER_OPEN,
        PaletteAction::ShowShortcuts => &assets::KEYBOARD,
        PaletteAction::OpenTrash | PaletteAction::EmptyTrash => &assets::TRASH,
        PaletteAction::RestoreAllTrash => &assets::REFRESH,
        PaletteAction::OpenSettings => &assets::SETTINGS_GEAR,
        PaletteAction::OpenPlugins => &assets::PUZZLE,
        PaletteAction::AutoTagSelection => &assets::SPARKLE,
        PaletteAction::ToggleLoupe => &assets::LOUPE_MAGNIFIER,
        PaletteAction::SyncFromApp => &assets::REFRESH,
        PaletteAction::ImportFromApp => &assets::IMPORT,
        PaletteAction::RandomImage => &assets::IMAGE_OUTLINE,
        PaletteAction::SyncToEagle => &assets::REFRESH,
        PaletteAction::OpenQuickSwitcher => &assets::FOLDER_OPEN,
        PaletteAction::OpenActions => &crate::actions_ui::ACTIONS_GLYPH,
        PaletteAction::OpenViewLayout => &assets::GRID_LAYOUT,
        PaletteAction::FindSimilar => &crate::filter_ui::IMAGE_SEARCH,
        PaletteAction::GridMoreColumns => &assets::PLUS,
        PaletteAction::GridFewerColumns => &assets::MINUS,
        PaletteAction::RotateImageCw => &assets::ROTATE_CW,
        PaletteAction::RotateImageCcw => &crate::viewer::edit::ROTATE_CCW,
        PaletteAction::FlipImageHorizontal => &assets::FLIP_H,
        PaletteAction::FlipImageVertical => &crate::viewer::edit::FLIP_V,
        PaletteAction::CropImage => &crate::viewer::edit::CROP,
        PaletteAction::ResetImageEdits => &assets::UNDO,
        PaletteAction::SetCustomThumbnail => &assets::IMAGE_OUTLINE,
        PaletteAction::ResetThumbnail => &assets::UNDO,
    }
}

pub(crate) fn key_hint(label: &'static str, keys: &'static str, theme: &PhoenixTheme) -> El {
    row()
        .gap(4.0)
        .center_y()
        .child(
            el().h(18.0)
                .min_w(18.0)
                .px(4.0)
                .radius(4.0)
                .center()
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text(keys)
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                ),
        )
        .child(
            text(label)
                .font(TYPE_MICRO)
                .color(theme.text_secondary)
                .truncate(),
        )
}

fn palette_footer(theme: &PhoenixTheme) -> El {
    row()
        .key("palette-footer")
        .w_full()
        .h(26.0)
        .px(14.0)
        .gap(16.0)
        .center_y()
        .fill(theme.sidebar)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(key_hint("Move", "↑↓", theme))
        .child(key_hint("Open", "↵", theme))
        .child(key_hint("Close", "Esc", theme))
}

// ── Filter popover ─────────────────────────────────────────────────────────────────────────

/// The filter popover (Color, Tags, Folder, Shape, Rating, Types, or the `+` menu): see
/// `filter_ui`. Anchored directly to the chip that opened it so it always appears right
/// underneath its trigger.
pub fn filter_popover_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    crate::filter_ui::popover_view(state, theme, cx)
}

pub(crate) fn section_label(label: &str, theme: &PhoenixTheme) -> El {
    text(label.to_string())
        .font(TYPE_MICRO_SEMIBOLD)
        .color(theme.text_tertiary)
}

// ── Modals ─────────────────────────────────────────────────────────────────────────────────

/// Backdrop blur behind every modal scrim (matches Settings).
pub(crate) const MODAL_BACKDROP_BLUR: f32 = 8.0;

/// Full-window dimmed scrim that centres a modal panel; a press outside it, or Escape, runs
/// `close`.
pub(crate) fn modal_scrim(
    key: &'static str,
    theme: &PhoenixTheme,
    close: fn(&mut DesktopState),
    panel: El,
) -> El {
    col()
        .key(key)
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(scrim(theme))
        .backdrop_blur(MODAL_BACKDROP_BLUR)
        .raise()
        .modal(true, close)
        .on_escape(move |s: &mut DesktopState, _tx| close(s))
        .child(panel)
}

/// The panel chrome shared by the modals: elevated surface, hairline border and soft shadow.
pub(crate) fn modal_panel(
    key: &'static str,
    width: f32,
    theme: &PhoenixTheme,
    close: fn(&mut DesktopState),
) -> El {
    col()
        .key(key)
        .instant_changes()
        .w(width)
        .max_w(width)
        .fill(theme.surface_elevated)
        .border(1.0, theme.border)
        .radius(ui::RADIUS_MODAL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_MODAL)
        .shadow(12.0, 40.0, shadow_color(theme))
        .transition(rune::Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .modal(true, close)
        .on_escape(move |s: &mut DesktopState, _tx| close(s))
}

/// Modal header height shared by modal dialogs and scroll-budget calculations.
const MODAL_HEADER_HEIGHT: f32 = 44.0;
/// Modal footer action button height shared by modal dialogs and scroll-budget calculations.
pub(crate) const MODAL_BUTTON_HEIGHT: f32 = 28.0;

/// Modal header: glyph, title and an Esc keycap close control.
pub(crate) fn modal_header(
    key: &'static str,
    close_key: &'static str,
    glyph: &'static rune::Icon,
    title: &'static str,
    theme: &PhoenixTheme,
    close: fn(&mut DesktopState),
) -> El {
    row()
        .key(key)
        .w_full()
        .h(MODAL_HEADER_HEIGHT)
        .px(14.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(icon(glyph, 17.0).color(theme.accent))
        .child(text(title).font(ui::TYPE_TITLE).color(theme.text_primary))
        .child(el().grow(1.0))
        .child(
            el().key(close_key)
                .role("button")
                .label("Close")
                .focusable(true)
                .h(22.0)
                .px(6.0)
                .radius(4.0)
                .center()
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .focus_ring(2.0, 1.0, theme.selection)
                .child(
                    text("Esc")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                )
                .on_press(move |s: &mut DesktopState| close(s)),
        )
}

/// A 28 pt modal button: filled accent when primary, quiet control fill otherwise.
pub(crate) fn modal_button(
    key: &'static str,
    label: &'static str,
    primary: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .h(MODAL_BUTTON_HEIGHT)
        .px(14.0)
        .radius(5.0)
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .fill(if primary {
            theme.accent_fill
        } else {
            theme.ctl
        })
        .hover_fill(if primary {
            theme.accent_fill
        } else {
            theme.ctl_strong
        })
        .border(
            1.0,
            if primary {
                theme.accent_fill
            } else {
                theme.border
            },
        )
        .focus_ring(2.0, 1.0, theme.selection)
        .child(text(label).font(TYPE_CONTROL_MEDIUM).color(if primary {
            theme.on_accent
        } else {
            theme.text_primary
        }))
        .on_press(on_press)
}

fn close_pairing(state: &mut DesktopState) {
    state.close_pairing_modal();
}

fn close_smart_folder_editor(state: &mut DesktopState) {
    state.smart_folder_editor_open = false;
    state.smart_folder_editing_id = None;
    state.smart_folder_clear_confirm = false;
}

// ── Mobile pairing modal ───────────────────────────────────────────────────────────────────

/// Encodes `uri` into a high-contrast black-on-white RGBA QR code bitmap with a standard
/// 4-module quiet zone, cached by URI so rendering the pairing modal at 60 fps does no work.
pub(crate) fn pairing_qr_pixels(uri: &str) -> Option<Pixels> {
    static CACHE: OnceLock<Mutex<Option<(String, Pixels)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((cached_uri, pixels)) = guard.as_ref()
        && cached_uri == uri
    {
        return Some(pixels.clone());
    }

    let code =
        qrcode::QrCode::with_error_correction_level(uri.as_bytes(), qrcode::EcLevel::M).ok()?;
    let width = code.width();
    if width == 0 {
        return None;
    }
    let quiet = 4usize;
    let dim = width + quiet * 2;
    // 1 px per QR module rendered with `ImageFilter::Nearest`: zero CPU scaling overhead and
    // zero grey anti-aliased edge pixels at any display scale factor.
    let mut raw = vec![255u8; dim * dim * 4];
    for my in 0..width {
        for mx in 0..width {
            if code[(mx, my)] == qrcode::Color::Dark {
                let off = ((my + quiet) * dim + (mx + quiet)) * 4;
                raw[off] = 0;
                raw[off + 1] = 0;
                raw[off + 2] = 0;
                raw[off + 3] = 255;
            }
        }
    }
    let dim_u32 = u32::try_from(dim).ok()?;
    let pixels = Pixels::from_rgba(dim_u32, dim_u32, raw);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((uri.to_string(), pixels.clone()));
    }
    Some(pixels)
}

/// Suzaku Mobile pairing card with live LAN status, a QR code and controls to copy the full `suzaku://pair?...`
/// link or the two manual fields. Avoid putting the bearer token in selectable UI text.
pub fn pairing_modal_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    let (window_w, _) = cx.window_size();
    let width = PAIRING_MODAL_WIDTH.min((window_w - 2.0 * PALETTE_WINDOW_MARGIN).max(320.0));
    modal_scrim(
        "pairing-modal-scrim",
        theme,
        close_pairing,
        pairing_panel(state, theme, width, cx.window_size().1),
    )
}

fn pairing_url_chip_label(url: &str) -> String {
    let authority = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or(url);
    let host_no_port = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    let is_rfc1918_172 = host_no_port
        .strip_prefix("172.")
        .and_then(|rest| rest.split('.').next())
        .and_then(|octet| octet.parse::<u8>().ok())
        .is_some_and(|n| (16..=31).contains(&n));
    if host_no_port.ends_with(".ts.net") {
        format!("Tailscale DNS ({host_no_port})")
    } else if host_no_port.starts_with("100.") {
        format!("Tailscale ({host_no_port})")
    } else if host_no_port.starts_with("192.168.")
        || host_no_port.starts_with("10.")
        || is_rfc1918_172
    {
        format!("LAN ({host_no_port})")
    } else {
        authority.to_string()
    }
}

fn pairing_panel(state: &DesktopState, theme: &PhoenixTheme, width: f32, height: f32) -> El {
    let uri = state.effective_pairing_uri();
    let lan_on = state.pairing_lan_enabled || state.pairing_uri.is_some();
    let ready = uri.is_some();
    let invalid = state.pairing_uri.is_some() && !ready;
    let busy = state.pairing_busy;

    let status_text = if busy {
        "Updating Suzaku Server…"
    } else if invalid {
        "Check the server address"
    } else if ready {
        "LAN Access Ready"
    } else if state.pairing_daemon_reachable {
        "LAN access is off"
    } else {
        "Suzaku Server offline"
    };

    let status = row()
        .key("pairing-status")
        .h(24.0)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .radius(ui::RADIUS_PANEL)
        .center_y()
        .fill(if ready {
            with_alpha(theme.accent, 0.14)
        } else {
            theme.ctl
        })
        .border(1.0, theme.border)
        .child(el().size(7.0, 7.0).radius(3.5).fill(if ready {
            rgba(74, 190, 100, 1.0)
        } else if busy {
            theme.accent
        } else {
            theme.text_tertiary
        }))
        .child(
            text(status_text)
                .key("pairing-status-text")
                .font(TYPE_MICRO_CONTROL)
                .color(theme.text_primary),
        );

    // Direct inline LAN Access toggle right in this window — zero tray-menu hunting!
    let lan_toggle_row = row()
        .key("pairing-lan-toggle-row")
        .w_full()
        .padding(10.0)
        .gap(10.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center_y()
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .shrink()
                .gap(2.0)
                .child(
                    text("Local network sharing")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(theme.text_primary)
                        .w_full()
                        .wrap(),
                )
                .child(
                    text(if lan_on {
                        "Connect your phone to the same network."
                    } else {
                        "Enable LAN access to create a pairing link."
                    })
                    .font(TYPE_MICRO)
                    .color(theme.text_secondary)
                    .w_full()
                    .wrap(),
                ),
        )
        .child(modal_button(
            "pairing-toggle-lan",
            if busy {
                "Working…"
            } else if lan_on {
                "Disable LAN"
            } else {
                "Enable LAN Access"
            },
            !lan_on,
            theme,
            move |s: &mut DesktopState, _tx: &mut Tx| {
                if !s.pairing_busy {
                    s.toggle_pairing_lan(!lan_on);
                }
            },
        ));

    let mut body = col()
        .key("pairing-body")
        .instant_changes()
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(row().w_full().child(status))
        .child(lan_toggle_row);

    if let Some(err) = state.pairing_error.as_deref() {
        body = body.child(
            text(err)
                .key("pairing-error")
                .font(TYPE_MICRO)
                .color(theme.destructive)
                .w_full()
                .wrap(),
        );
    }

    if state.pairing_uri.is_some() {
        // Flexible URL picker: detected Tailscale / LAN address chips + custom URL input so
        // users can pair over Tailscale, MagicDNS, reverse proxy, or any custom host.
        let mut url_section = col()
            .key("pairing-url-section")
            .w_full()
            .gap(ui::GAP_INLINE);
        if !state.pairing_urls.is_empty() {
            let mut pills = row().key("pairing-url-chips").w_full().flex_wrap().gap(5.0);
            for (idx, candidate) in state.pairing_urls.iter().enumerate() {
                let cand_url = candidate.clone();
                let active = state
                    .pairing_custom_url
                    .trim()
                    .eq_ignore_ascii_case(candidate)
                    || (state.pairing_custom_url.trim().is_empty() && idx == 0);
                pills = pills.child(
                    el().key(format!("pairing-url-chip-{idx}"))
                        .h(22.0)
                        .px(8.0)
                        .radius(11.0)
                        .center()
                        .role("button")
                        .label(pairing_url_chip_label(candidate))
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(if active {
                            with_alpha(theme.accent, 0.18)
                        } else {
                            theme.ctl
                        })
                        .border(1.0, if active { theme.accent } else { theme.border })
                        .hover_fill(theme.ctl_strong)
                        .on_press(move |s: &mut DesktopState| {
                            s.pairing_url_edit = TextEdit::new(&cand_url);
                            s.set_pairing_custom_url(cand_url.clone());
                        })
                        .child(
                            text(pairing_url_chip_label(candidate))
                                .font(TYPE_MICRO_CONTROL)
                                .color(if active {
                                    theme.accent
                                } else {
                                    theme.text_secondary
                                }),
                        ),
                );
            }
            url_section = url_section.child(pills);
        }
        url_section = url_section.child(
            row()
                .key("pairing-url-field")
                .w_full()
                .h(30.0)
                .px(8.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .fill(theme.surface)
                .border(
                    1.0,
                    if invalid {
                        theme.destructive
                    } else {
                        theme.border
                    },
                )
                .child(
                    text("URL")
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.text_tertiary),
                )
                .child(
                    text_input(&state.pairing_url_edit, TYPE_MICRO.mono())
                        .key("pairing-url-input")
                        .label("Custom pairing server URL")
                        .single_line()
                        .align_y(Align::Center)
                        .placeholder(
                            "http://100.x.y.z:47120 or https://my-host.ts.net",
                            theme.text_tertiary,
                        )
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .fill(Color::TRANSPARENT)
                        .focusable(true)
                        .grow(1.0)
                        .min_w(0.0)
                        .h(26.0)
                        .on_edit(|s: &mut DesktopState| &mut s.pairing_url_edit)
                        .on_input_change(|s: &mut DesktopState, _| {
                            let raw = s.pairing_url_edit.text.clone();
                            s.set_pairing_custom_url(raw);
                        }),
                ),
        );
        if invalid {
            url_section = url_section.child(
                text("Enter a host or HTTP(S) address without a path, such as https://host.ts.net. Ports must be 1–65535.")
                    .key("pairing-url-error")
                    .font(TYPE_MICRO)
                    .color(theme.destructive)
                    .wrap(),
            );
        }
        body = body.child(url_section);
    }

    if let Some(uri) = &uri {
        if let Some(qr_pixels) = pairing_qr_pixels(uri) {
            body = body.child(
                row()
                    .key("pairing-qr-wrap")
                    .w_full()
                    .center()
                    .py(2.0)
                    .child(
                        el().key("pairing-qr-card")
                            .size(196.0, 196.0)
                            .padding(8.0)
                            .radius(ui::RADIUS_PANEL)
                            .continuous_corners()
                            .center()
                            .fill(Color::WHITE)
                            .border(1.0, theme.border)
                            .shadow(
                                6.0,
                                18.0,
                                rgba(0, 0, 0, if theme.dark { 0.35 } else { 0.08 }),
                            )
                            .child(
                                el().key("pairing-qr-image")
                                    .size(180.0, 180.0)
                                    .pixels_fit(&qr_pixels, SurfaceFit::Fit)
                                    .image_filter(ImageFilter::Nearest),
                            ),
                    ),
            );
        }
        body = body.child(
            text("In Desktop Sync, scan the QR code or paste the pairing link. To connect manually, enter the address first, then the access code.")
                .key("pairing-hint")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        );
        let mut manual = row()
            .key("pairing-manual")
            .w_full()
            .flex_wrap()
            .gap(ui::GAP_ROW)
            .justify_center();
        if let Some(address) = crate::state::extract_pairing_url_param(uri) {
            manual = manual.child(modal_button(
                "pairing-copy-address",
                "Copy address",
                false,
                theme,
                move |s, tx| {
                    tx.copy(address.clone());
                    s.status_toast = Some("Copied desktop address".into());
                },
            ));
        }
        if let Some(code) = crate::state::pairing_access_code(uri) {
            manual = manual.child(modal_button(
                "pairing-copy-code",
                "Copy access code",
                false,
                theme,
                move |s, tx| {
                    tx.copy_secret(code.clone(), std::time::Duration::from_secs(120));
                    s.status_toast = Some("Copied access code for 2 minutes".into());
                },
            ));
        }
        body = body.child(manual);
    } else if state.pairing_uri.is_none() {
        body = body.child(
            text(if state.pairing_daemon_reachable {
                "Click “Enable LAN Access” above to start sharing your library and generate a pairing link."
            } else {
                "Start Suzaku Server (suzakud) or click “Enable LAN Access” above to connect."
            })
            .key("pairing-instructions")
            .font(TYPE_META)
            .color(theme.text_secondary)
            .w_full()
            .wrap(),
        );
    }

    let mut actions = row()
        .key("pairing-actions")
        .instant_changes()
        .w_full()
        .gap(ui::GAP_ROW)
        .center_y()
        .pt(4.0);
    if let Some(uri) = uri {
        actions = actions.child(modal_button(
            "pairing-copy",
            "Copy Pairing Link",
            true,
            theme,
            move |s: &mut DesktopState, tx: &mut Tx| {
                tx.copy_secret(uri.clone(), std::time::Duration::from_secs(120));
                s.status_toast = Some("Copied pairing link for 2 minutes".into());
            },
        ));
    }
    actions = actions
        .child(modal_button(
            "pairing-refresh",
            "Refresh",
            false,
            theme,
            |s: &mut DesktopState, _tx: &mut Tx| s.open_pairing_modal(),
        ))
        .child(el().grow(1.0))
        .child(modal_button(
            "pairing-close",
            "Close",
            false,
            theme,
            |s: &mut DesktopState, _tx: &mut Tx| close_pairing(s),
        ));

    modal_panel("pairing-modal", width, theme, close_pairing)
        .child(modal_header(
            "pairing-header",
            "pairing-header-close",
            &assets::MOBILE_PAIR,
            "Pair Suzaku Mobile",
            theme,
            close_pairing,
        ))
        .child(
            col()
                .key("pairing-scroll")
                .w_full()
                .max_h((height - 132.0).max(160.0))
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(12.0)
                .child(body),
        )
        .child(
            actions
                .px(14.0)
                .py(10.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], theme.border),
        )
}

// ── Smart Folder editor modal ──────────────────────────────────────────────────────────────

/// Plain-language lines describing every active filter, in the order the popover lists them.
#[cfg(test)]
fn filter_summary(state: &DesktopState) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(rating) = state.filter.min_rating {
        lines.push(if rating >= 5 {
            "Rating: 5★".to_string()
        } else {
            format!("Rating: {rating}★ and up")
        });
    }
    if !state.filter.kinds.is_empty() {
        let kinds: Vec<&str> = state
            .filter
            .kinds
            .iter()
            .map(|kind| match kind {
                MediaKind::Image => "Image",
                MediaKind::AnimatedImage => "Animated / GIF",
                MediaKind::Video => "Video",
                MediaKind::Other => "Other",
            })
            .collect();
        lines.push(format!("Media types: {}", kinds.join(", ")));
    }
    if !state.filter.extensions.is_empty() {
        let exts: Vec<String> = state
            .filter
            .extensions
            .iter()
            .map(|ext| ext.to_uppercase())
            .collect();
        lines.push(format!("Extensions: {}", exts.join(", ")));
    }
    if let Some(orientation) = state.orientation_filter {
        lines.push(format!(
            "Orientation: {}",
            match orientation {
                OrientationFilter::Portrait => "Portrait",
                OrientationFilter::Landscape => "Landscape",
                OrientationFilter::Square => "Square",
            }
        ));
    }
    if let Some(color) = state.active_color_filter {
        lines.push(format!("Color: {}", color.label()));
    }
    if state.filter.unseen_only {
        lines.push("Unseen only".to_string());
    }
    if state.filter.favourite_only {
        lines.push("Favorites only".to_string());
    }
    let tag_names: Vec<String> = state
        .filter
        .tags
        .iter()
        .filter_map(|pred| match pred {
            phoenix_core::TagPredicate::Has(id) => state
                .tag_catalog
                .get(id)
                .map(|info| format!("#{}", info.name)),
            phoenix_core::TagPredicate::HasExact(id) => state
                .tag_catalog
                .get(id)
                .map(|info| format!("=#{}", info.name)),
            phoenix_core::TagPredicate::Not(id) => state
                .tag_catalog
                .get(id)
                .map(|info| format!("-#{}", info.name)),
            phoenix_core::TagPredicate::NotExact(id) => state
                .tag_catalog
                .get(id)
                .map(|info| format!("-=#{}", info.name)),
            _ => None,
        })
        .collect();
    if !tag_names.is_empty() {
        lines.push(format!("Tags: {}", tag_names.join(", ")));
    }
    if !state.filter.oklab_bins.is_empty() {
        lines.push(format!(
            "Palette colors: {} bin(s)",
            state.filter.oklab_bins.len()
        ));
    }
    if !state.search_query.trim().is_empty() {
        lines.push(format!("Search: “{}”", state.search_query.trim()));
    }
    if state.untagged_only {
        lines.push("Untagged only".to_string());
    }
    if state.unsorted_only {
        lines.push("Unsorted only".to_string());
    }
    lines
}

#[path = "smart_folder_editor.rs"]
mod smart_folder_editor;

pub use smart_folder_editor::smart_folder_editor_view;

// ── Shared paint helpers ───────────────────────────────────────────────────────────────────

pub(crate) fn scrim(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(0, 0, 0, 0.58)
    } else {
        rgba(12, 14, 20, 0.34)
    }
}

fn hover_chip(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        Color {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 0.08,
        }
    } else {
        Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.05,
        }
    }
}

pub(crate) fn with_alpha(c: Color, a: f32) -> Color {
    Color {
        r: c.r,
        g: c.g,
        b: c.b,
        a,
    }
}

pub(crate) fn shadow_color(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.36,
        }
    } else {
        Color {
            r: 0.06,
            g: 0.09,
            b: 0.16,
            a: 0.14,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ColorFilterBucket;
    use crate::theme::{FILTER_BAR_HEIGHT, TOOLBAR_HEIGHT};
    use phoenix_core::{ContentRating, ItemId};
    use rune::{Env, Mods, Runtime};

    fn folder(id: u32, name: &str, pinned: bool, items: u32) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: None,
            name: name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned,
            unseen_count: 0,
            item_count: items,
            eagle_extra_json: None,
        }
    }

    fn item(id: u32, name: &str, ext: &str) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: name.to_string(),
            ext: ext.to_string(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    fn titles(entries: &[PaletteEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.title.as_str()).collect()
    }

    // ── Ranking ──────────────────────────────────────────────────────────────────────────

    #[test]
    fn empty_query_lists_commands_then_smart_folders_then_top_folders() {
        let folders = vec![
            folder(2, "Zebra Set", false, 3),
            folder(1, "Alpha Set", false, 9),
        ];
        let items = [item(1, "unrelated.png", "png")];
        let ranked = rank_with_extras(
            "",
            &folders,
            &items.iter().collect::<Vec<_>>(),
            &[(TagId(1), "sunset".to_string())],
            &[(0, "Top Rated".to_string())],
            true,
        );

        let titles = titles(&ranked);
        let n = QUICK_ACTIONS.len();
        assert_eq!(
            &titles[..8],
            &[
                "Open Duplicates",
                "Pair Suzaku Mobile",
                "Save Smart Folder",
                "Switch Layout: Justified",
                "Switch Layout: Grid",
                "Switch Layout: Masonry",
                "Switch Layout: List",
                "Toggle Captions",
            ]
        );
        assert_eq!(&titles[n..], &["Top Rated", "Alpha Set", "Zebra Set"]);
        assert!(
            ranked
                .iter()
                .all(|e| e.kind != PaletteEntryKind::Item && e.kind != PaletteEntryKind::Tag),
            "items and tags only appear once the user types"
        );
        assert!(ranked[0].score > ranked[n].score);
    }

    #[test]
    fn commands_cover_every_required_palette_action() {
        let titles: Vec<&str> = QUICK_ACTIONS.iter().map(|spec| spec.title).collect();
        for expected in [
            "Open Duplicates",
            "Pair Suzaku Mobile",
            "Switch Layout: Justified",
            "Switch Layout: Grid",
            "Switch Layout: Masonry",
            "Switch Layout: List",
            "Toggle Captions",
            "Include Subfolder Items",
            "Toggle Dark/Light Theme",
            "Save Smart Folder",
        ] {
            assert!(titles.contains(&expected), "missing command {expected:?}");
        }
        // Sync from Eagle is the native adopted-library sync, not the retired Eagle plugin UI.
        for spec in QUICK_ACTIONS.iter().filter(|spec| {
            !matches!(
                spec.action,
                PaletteAction::SyncFromApp
                    | PaletteAction::ImportFromApp
                    | PaletteAction::SyncToEagle
            )
        }) {
            let lower =
                format!("{} {} {}", spec.title, spec.subtitle, spec.keywords).to_lowercase();
            assert!(
                !lower.contains("eagle") && !lower.contains("phoenix"),
                "{:?} still mentions the retired Eagle UI or the old brand",
                spec.title
            );
        }
    }

    #[test]
    fn tags_and_smart_folders_are_searchable() {
        let tags = vec![
            (TagId(5), "Sunset".to_string()),
            (TagId(6), "Forest".to_string()),
        ];
        let smart = vec![(0, "Sunset Favourites".to_string())];
        let ranked = rank_with_extras("sunset", &[], &[], &tags, &smart, false);
        // An exact tag name outranks a Smart Folder that only starts with the query.
        assert_eq!(titles(&ranked), vec!["Sunset", "Sunset Favourites"]);
        assert_eq!(ranked[0].kind, PaletteEntryKind::Tag);
        assert_eq!(ranked[0].action, PaletteAction::Tag(TagId(5)));
        assert_eq!(ranked[0].subtitle, "Tag");
        assert_eq!(ranked[1].kind, PaletteEntryKind::SmartFolder);
        assert_eq!(ranked[1].action, PaletteAction::SmartFolder(0));

        let ranked = rank_with_extras("fav", &[], &[], &tags, &smart, false);
        assert_eq!(titles(&ranked), vec!["Sunset Favourites"]);
    }

    #[test]
    fn empty_query_prefers_pinned_folders() {
        let folders = vec![folder(1, "a set", false, 1), folder(2, "z set", true, 1)];
        let ranked = rank_palette_matches("   ", &folders, &[]);
        let folder_titles: Vec<&str> = ranked
            .iter()
            .filter(|e| e.kind == PaletteEntryKind::Folder)
            .map(|e| e.title.as_str())
            .collect();
        assert_eq!(folder_titles, vec!["z set", "a set"]);
    }

    #[test]
    fn exact_prefix_beats_substring_and_fuzzy() {
        let folders = vec![
            folder(1, "Sunset", false, 0),
            folder(2, "House of Sun", false, 0),
            folder(3, "Sahara Umbrella Network", false, 0),
            folder(4, "Sun", false, 0),
        ];
        let ranked = rank_palette_matches("sun", &folders, &[]);
        assert_eq!(
            titles(&ranked),
            vec!["Sun", "Sunset", "House of Sun", "Sahara Umbrella Network"]
        );
    }

    #[test]
    fn folders_rank_above_equally_named_items() {
        let folders = vec![folder(1, "Cover", false, 0)];
        let items = vec![item(2, "Cover", "png")];
        let ranked = rank_palette_matches("cover", &folders, &items);
        assert_eq!(ranked[0].kind, PaletteEntryKind::Folder);
        assert_eq!(ranked[1].kind, PaletteEntryKind::Item);
        assert!(ranked[0].score > ranked[1].score);
    }

    #[test]
    fn japanese_folder_and_item_names_match_substrings() {
        let folders = vec![
            folder(1, "森美術館", false, 4),
            folder(2, "東京写真部", false, 8),
        ];
        let items = vec![item(3, "森の朝", "jpg")];

        let ranked = rank_palette_matches("森", &folders, &items);
        assert_eq!(titles(&ranked), vec!["森美術館", "森の朝"]);

        let ranked = rank_palette_matches("写真", &folders, &items);
        assert_eq!(titles(&ranked), vec!["東京写真部"]);
    }

    #[test]
    fn katakana_hiragana_and_fullwidth_queries_fold() {
        let folders = vec![folder(1, "トウキョウ写真", false, 2)];
        let ranked = rank_palette_matches("とうきょう", &folders, &[]);
        assert_eq!(titles(&ranked), vec!["トウキョウ写真"]);

        let ranked = rank_palette_matches("ｔｈｅｍｅ", &[], &[]);
        assert_eq!(titles(&ranked), vec!["Toggle Dark/Light Theme"]);
    }

    #[test]
    fn lowercasing_handles_latin_diacritics() {
        let folders = vec![folder(1, "Été à Paris", false, 1)];
        let ranked = rank_palette_matches("été", &folders, &[]);
        assert_eq!(titles(&ranked), vec!["Été à Paris"]);
    }

    #[test]
    fn quick_actions_match_titles_and_keywords() {
        let ranked = rank_palette_matches("assistant", &[], &[]);
        assert_eq!(titles(&ranked), vec!["Toggle Assistant"]);
        assert_eq!(ranked[0].action, PaletteAction::ToggleAssistant);

        let ranked = rank_palette_matches("unread", &[], &[]);
        assert_eq!(titles(&ranked), vec!["Show Unseen"]);
        assert_eq!(ranked[0].action, PaletteAction::ShowUnseen);
    }

    #[test]
    fn the_palette_lists_actions_and_opens_the_panel() {
        let ranked = rank_palette_matches("workflow", &[], &[]);
        assert_eq!(titles(&ranked), vec!["Actions"]);
        let mut state = DesktopState {
            command_palette_open: true,
            ..DesktopState::default()
        };
        apply_palette_action(&mut state, ranked[0].action);
        assert!(state.actions.open && !state.command_palette_open);
    }

    #[test]
    fn fuzzy_subsequence_prefers_compact_matches() {
        let folders = vec![
            folder(1, "T s u m i h o n", false, 0),
            folder(2, "Tsumihon", false, 0),
        ];
        let ranked = rank_palette_matches("tsmh", &folders, &[]);
        assert_eq!(titles(&ranked), vec!["Tsumihon", "T s u m i h o n"]);
    }

    #[test]
    fn subtitles_name_the_kind_and_size_plainly() {
        let folders = vec![folder(1, "One", false, 1), folder(2, "Many", false, 3)];
        let items = vec![item(3, "photo", "png")];
        let ranked = rank_palette_matches("", &folders, &items);
        let subtitle = |title: &str| {
            ranked
                .iter()
                .find(|e| e.title == title)
                .map(|e| e.subtitle.as_str())
        };
        assert_eq!(subtitle("Toggle Dark/Light Theme"), Some("Appearance"));
        assert_eq!(subtitle("Toggle Assistant"), Some("Panel"));
        assert_eq!(subtitle("One"), Some("1 item"));
        assert_eq!(subtitle("Many"), Some("3 items"));

        let ranked = rank_palette_matches("photo", &folders, &items);
        assert_eq!(ranked[0].subtitle, "PNG");
    }

    #[test]
    fn no_match_returns_empty() {
        let folders = vec![folder(1, "Alpha", false, 0)];
        let items = vec![item(2, "Beta", "png")];
        assert!(rank_palette_matches("zzzzzz", &folders, &items).is_empty());
    }

    #[test]
    fn scores_are_sorted_descending_and_kind_monotonic() {
        let folders = vec![folder(1, "theme", false, 0)];
        let ranked = rank_palette_matches("theme", &folders, &[]);
        assert!(ranked.windows(2).all(|w| w[0].score >= w[1].score));
        assert_eq!(ranked[0].kind, PaletteEntryKind::Folder);
        assert_eq!(ranked[1].action, PaletteAction::ToggleTheme);
    }

    // ── Headless UI ──────────────────────────────────────────────────────────────────────

    fn theme_for(state: &DesktopState) -> PhoenixTheme {
        PhoenixTheme::for_mode(state.dark)
    }

    fn test_view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        let theme = theme_for(state);
        let mut root = col().key("test-root").w_full().h_full().fill(theme.bg);
        if state.command_palette_open {
            root = root.child(command_palette_view(state, &theme, cx));
        }
        if state.filter_popover_open {
            root = root.child(filter_popover_view(state, &theme, cx));
        }
        if state.pairing_modal_open {
            root = root.child(pairing_modal_view(state, &theme, cx));
        }
        if state.smart_folder_editor_open {
            root = root.child(smart_folder_editor_view(state, &theme, cx));
        }
        root
    }

    fn runtime(state: DesktopState) -> Runtime<DesktopState> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        Runtime::new(state, test_view, (1200.0, 800.0), env)
    }

    fn palette_state() -> DesktopState {
        DesktopState {
            command_palette_open: true,
            folders: vec![
                folder(1, "Sunset Set", false, 12),
                folder(2, "Forest", false, 3),
            ],
            store: crate::item_store::ItemStore::from_items(vec![item(
                10,
                "sunset panorama",
                "png",
            )]),
            ..DesktopState::default()
        }
    }

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt.find(key).expect("control is presented and findable");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
    }

    fn key(rt: &mut Runtime<DesktopState>, key: Key) {
        rt.key(KeyEvent {
            key,
            mods: Mods::default(),
        });
        rt.frame(0.0);
    }

    #[test]
    fn typing_updates_the_query_and_escape_closes() {
        let mut rt = runtime(palette_state());
        rt.frame(0.0);

        for ch in ["s", "u", "n"] {
            key(&mut rt, Key::Text(ch.to_string()));
        }
        assert_eq!(rt.state.command_palette_query, "sun");

        key(&mut rt, Key::Backspace);
        assert_eq!(rt.state.command_palette_query, "su");

        key(&mut rt, Key::Escape);
        assert!(!rt.state.command_palette_open);
    }

    #[test]
    fn typing_japanese_into_the_query_keeps_unicode_intact() {
        let mut rt = runtime(palette_state());
        rt.frame(0.0);

        key(&mut rt, Key::Text("森".to_string()));
        key(&mut rt, Key::Text("の".to_string()));
        assert_eq!(rt.state.command_palette_query, "森の");
        assert!(rt.presented("palette-input").is_some());
    }

    #[test]
    fn select_all_and_paste_replace_the_query() {
        let mut state = palette_state();
        state.set_command_palette_query("sunset");
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert_eq!(rt.state.command_palette_query, "sunset");

        // ⌘A / Ctrl-A selects the whole query, then the paste replaces the selection.
        rt.key(KeyEvent {
            key: Key::Command('a'),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        rt.paste("forest");
        rt.frame(0.0);

        assert_eq!(rt.state.command_palette_query, "forest");
        assert_eq!(rt.state.command_palette_edit.text, "forest");
        assert!(rt.presented("palette-input").is_some());
    }

    #[test]
    fn paste_reranks_results_so_enter_runs_the_pasted_match() {
        let mut rt = runtime(palette_state());
        rt.frame(0.0);
        // The empty query's top result is a quick action, not the Forest set.
        assert_ne!(rt.state.selected_item, Some(ItemId(10)));

        rt.paste("forest");
        rt.frame(0.0);
        assert_eq!(rt.state.command_palette_query, "forest");

        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.active_folder, Some(FolderId(2)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert!(!rt.state.command_palette_open);
    }

    #[test]
    fn clicking_a_folder_result_jumps_and_closes() {
        let mut state = palette_state();
        state.set_command_palette_query("forest");
        let mut rt = runtime(state);
        rt.frame(0.0);

        click(&mut rt, "palette-result-0");
        assert_eq!(rt.state.active_folder, Some(FolderId(2)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert!(!rt.state.command_palette_open);
    }

    #[test]
    fn clicking_an_item_result_selects_and_closes() {
        let mut state = palette_state();
        state.set_command_palette_query("panorama");
        let mut rt = runtime(state);
        rt.frame(0.0);

        click(&mut rt, "palette-result-0");
        assert_eq!(rt.state.selected_item, Some(ItemId(10)));
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert!(!rt.state.command_palette_open);
    }

    #[test]
    fn clicking_a_quick_action_runs_it_and_closes() {
        let mut state = palette_state();
        state.set_command_palette_query("theme");
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.state.dark);

        click(&mut rt, "palette-result-0");
        assert!(!rt.state.dark);
        assert!(!rt.state.command_palette_open);
    }

    #[test]
    fn enter_runs_the_top_result() {
        let mut state = palette_state();
        state.set_command_palette_query("inspector");
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.state.inspector_open);

        key(&mut rt, Key::Enter);
        assert!(!rt.state.inspector_open);
        assert!(!rt.state.command_palette_open);
    }

    #[test]
    fn close_button_and_backdrop_dismiss_the_palette() {
        let mut rt = runtime(palette_state());
        rt.frame(0.0);
        click(&mut rt, "palette-close");
        assert!(!rt.state.command_palette_open);

        let mut rt = runtime(palette_state());
        rt.frame(0.0);
        // A press on the scrim, outside the centred glass panel.
        rt.pointer_down(12.0, 12.0);
        rt.pointer_up(12.0, 12.0);
        rt.frame(0.0);
        assert!(!rt.state.command_palette_open);
    }

    #[test]
    fn palette_panel_clamps_to_a_narrow_window() {
        for width in [420.0, 520.0, 1024.0] {
            let mut rt = Runtime::new(
                palette_state(),
                test_view,
                (width, 640.0),
                Env::new(true, 1.0),
            );
            rt.frame(0.0);
            let (panel, _) = rt
                .presented("command-palette-panel")
                .expect("palette panel is drawn");
            assert!(panel[0] >= 0.0, "panel starts inside the window");
            assert!(
                panel[0] + panel[2] <= width + 0.5,
                "panel ends inside a {width}pt window: left {} width {}",
                panel[0],
                panel[2]
            );
            assert!(panel[2] >= PALETTE_MIN_WIDTH - 0.5);
        }
    }

    #[test]
    fn palette_uses_compact_desktop_geometry() {
        assert_eq!(PALETTE_WIDTH, 540.0);

        let mut rt = runtime(palette_state());
        rt.frame(0.0);

        let (panel, _) = rt
            .presented("command-palette-panel")
            .expect("palette panel is drawn");
        assert!(
            (panel[2] - PALETTE_WIDTH).abs() < 0.5,
            "panel is one crisp {}pt column: {}",
            PALETTE_WIDTH,
            panel[2]
        );

        let (header, _) = rt
            .presented("palette-input-wrap")
            .expect("input header is drawn");
        assert_eq!(header[3], 40.0, "query header is one 40pt desktop row");

        let (row, _) = rt
            .presented("palette-result-0")
            .expect("first result row is drawn");
        assert_eq!(row[3], 34.0, "result rows are dense 34pt rows");

        let (footer, _) = rt.presented("palette-footer").expect("footer is drawn");
        assert_eq!(footer[3], 26.0, "footer is a docked 26pt hints bar");
    }

    #[test]
    fn filter_popover_is_compact_and_clears_the_chrome_above_it() {
        let (filter_width, filter_top) = (
            crate::filter_ui::POPOVER_WIDTH,
            crate::filter_ui::POPOVER_TOP,
        );
        assert_eq!(filter_width, 312.0);
        assert_eq!(filter_top, TOOLBAR_HEIGHT + FILTER_BAR_HEIGHT + 6.0);
        assert_eq!(filter_top, 84.0);

        let mut rt = runtime(filter_state());
        rt.frame(0.0);

        let (popover, _) = rt
            .presented("filter-popover")
            .expect("filter popover is drawn");
        assert!(
            (popover[2] - filter_width).abs() < 0.5,
            "popover is a compact {}pt column: {}",
            filter_width,
            popover[2]
        );
        assert!(
            (popover[1] - filter_top).abs() < 0.5,
            "popover top {} sits at {}",
            popover[1],
            filter_top
        );
        assert!(
            popover[1] >= TOOLBAR_HEIGHT + FILTER_BAR_HEIGHT,
            "popover never covers the toolbar or filter bar"
        );
    }

    #[test]
    fn close_buttons_and_chips_keep_their_compact_geometry() {
        let mut state = palette_state();
        state.filter_popover_open = true;
        state.filter_ui.kind = crate::filter_ui::FilterKind::Types;
        let mut rt = runtime(state);
        rt.frame(0.0);

        let (close, _) = rt.presented("palette-close").expect("palette close button");
        assert!(
            close[2] >= 28.0 && (close[3] - 22.0).abs() <= 0.5,
            "Esc keycap has horizontal breathing room around its label: {}×{}",
            close[2],
            close[3]
        );

        let (close, _) = rt.presented("filter-close").expect("filter close button");
        assert_eq!((close[2], close[3]), (22.0, 22.0));

        let (chip, _) = rt
            .presented("filter-kind-image")
            .expect("kind chip is drawn");
        assert_eq!(chip[3], 24.0, "chips keep one crisp 24pt height");
    }

    fn filter_state() -> DesktopState {
        filter_state_on(crate::filter_ui::FilterKind::Add)
    }

    fn filter_state_on(kind: crate::filter_ui::FilterKind) -> DesktopState {
        let mut state = DesktopState {
            filter_popover_open: true,
            ..DesktopState::default()
        };
        state.show_filter_page(kind);
        state
    }

    #[test]
    fn kind_chips_toggle_filter_kinds() {
        let mut rt = runtime(filter_state_on(crate::filter_ui::FilterKind::Types));
        rt.frame(0.0);
        assert!(rt.state.filter.kinds.is_empty());

        click(&mut rt, "filter-kind-video");
        assert_eq!(rt.state.filter.kinds, vec![MediaKind::Video]);
        assert!(rt.state.filter_popover_open);

        click(&mut rt, "filter-kind-image");
        assert_eq!(
            rt.state.filter.kinds,
            vec![MediaKind::Video, MediaKind::Image]
        );

        click(&mut rt, "filter-kind-video");
        assert_eq!(rt.state.filter.kinds, vec![MediaKind::Image]);
    }

    #[test]
    fn rating_chips_set_and_clear_the_minimum_rating() {
        let mut rt = runtime(filter_state_on(crate::filter_ui::FilterKind::Rating));
        rt.frame(0.0);

        click(&mut rt, "filter-rating-4");
        assert_eq!(rt.state.filter.min_rating, Some(4));

        click(&mut rt, "filter-rating-2");
        assert_eq!(rt.state.filter.min_rating, Some(2));

        click(&mut rt, "filter-rating-any");
        assert_eq!(rt.state.filter.min_rating, None);
    }

    #[test]
    fn favourite_and_unseen_switches_toggle() {
        let mut rt = runtime(filter_state());
        rt.frame(0.0);

        click(&mut rt, "filter-favourite");
        assert!(rt.state.filter.favourite_only);

        click(&mut rt, "filter-unseen");
        assert!(rt.state.filter.unseen_only);

        click(&mut rt, "filter-favourite");
        assert!(!rt.state.filter.favourite_only);
        assert!(rt.state.filter.unseen_only);
    }

    #[test]
    fn reset_all_clears_every_choice() {
        let mut rt = runtime(filter_state());
        rt.frame(0.0);
        rt.state.filter.kinds = vec![MediaKind::Image, MediaKind::Video];
        rt.state.filter.min_rating = Some(5);
        rt.state.filter.favourite_only = true;
        rt.state.filter.unseen_only = true;
        rt.state.orientation_filter = Some(OrientationFilter::Landscape);
        rt.state.active_color_filter = Some(ColorFilterBucket::Blue);
        rt.state.untagged_only = true;
        rt.state.viewport.first_row = 40;
        rt.frame(0.0);

        click(&mut rt, "filter-clear");
        assert_eq!(rt.state.filter, phoenix_core::Filter::default());
        assert_eq!(rt.state.orientation_filter, None);
        assert_eq!(rt.state.active_color_filter, None);
        assert!(!rt.state.untagged_only);
        assert_eq!(
            rt.state.viewport.first_row, 0,
            "a changed query scrolls to the top"
        );
        assert!(rt.state.filter_popover_open);
    }

    #[test]
    fn filter_close_button_closes_the_popover() {
        let mut rt = runtime(filter_state());
        rt.frame(0.0);
        click(&mut rt, "filter-close");
        assert!(!rt.state.filter_popover_open);
    }

    #[test]
    fn orientation_chips_set_and_clear_the_shape_filter() {
        let mut rt = runtime(filter_state_on(crate::filter_ui::FilterKind::Shape));
        rt.frame(0.0);
        assert_eq!(rt.state.orientation_filter, None);

        click(&mut rt, "filter-orientation-portrait");
        assert_eq!(
            rt.state.orientation_filter,
            Some(OrientationFilter::Portrait)
        );

        click(&mut rt, "filter-orientation-landscape");
        assert_eq!(
            rt.state.orientation_filter,
            Some(OrientationFilter::Landscape)
        );

        click(&mut rt, "filter-orientation-square");
        assert_eq!(rt.state.orientation_filter, Some(OrientationFilter::Square));

        click(&mut rt, "filter-shape-any");
        assert_eq!(rt.state.orientation_filter, None);
    }

    #[test]
    fn filter_toggles_scroll_back_to_the_top() {
        let mut rt = runtime(filter_state_on(crate::filter_ui::FilterKind::Types));
        rt.state.viewport.first_row = 48;
        rt.frame(0.0);

        click(&mut rt, "filter-kind-image");
        assert_eq!(rt.state.viewport.first_row, 0);

        rt.update(|s, _| {
            s.viewport.first_row = 96;
            s.show_filter_page(crate::filter_ui::FilterKind::Shape);
        });
        rt.frame(0.0);
        click(&mut rt, "filter-orientation-landscape");
        assert_eq!(rt.state.viewport.first_row, 0);
    }

    // ── Commands ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn command_search_finds_the_new_commands() {
        let ranked = rank_palette_matches("duplicates", &[], &[]);
        assert_eq!(titles(&ranked), vec!["Open Duplicates"]);
        assert_eq!(ranked[0].action, PaletteAction::OpenDuplicates);

        let ranked = rank_palette_matches("pair", &[], &[]);
        assert_eq!(titles(&ranked), vec!["Pair Suzaku Mobile"]);
        assert_eq!(ranked[0].action, PaletteAction::PairMobile);

        let ranked = rank_palette_matches("fullscreen", &[], &[]);
        assert_eq!(titles(&ranked), vec!["Toggle Fullscreen"]);

        let ranked = rank_palette_matches("masonry", &[], &[]);
        assert_eq!(
            ranked[0].action,
            PaletteAction::SetLayout(LayoutMode::Masonry)
        );
    }

    #[test]
    fn layout_commands_switch_to_exactly_that_mode() {
        let mut state = DesktopState::default();
        for mode in [
            LayoutMode::Grid,
            LayoutMode::Masonry,
            LayoutMode::List,
            LayoutMode::Justified,
        ] {
            state.command_palette_open = true;
            apply_palette_action(&mut state, PaletteAction::SetLayout(mode));
            assert_eq!(state.layout_mode, mode);
            assert!(!state.command_palette_open);
        }
    }

    #[test]
    fn cycle_layout_action_rotates_through_every_mode() {
        let mut state = DesktopState::default();
        assert_eq!(state.layout_mode, LayoutMode::Justified, "Suzaku default");

        for expected in [
            LayoutMode::Grid,
            LayoutMode::Masonry,
            LayoutMode::List,
            LayoutMode::Justified,
        ] {
            apply_palette_action(&mut state, PaletteAction::CycleLayout);
            assert_eq!(state.layout_mode, expected);
        }
    }

    #[test]
    fn view_commands_toggle_captions_and_subfolders() {
        let mut state = DesktopState::default();
        assert!(state.show_captions && state.include_subfolders);

        apply_palette_action(&mut state, PaletteAction::ToggleCaptions);
        assert!(!state.show_captions);
        apply_palette_action(&mut state, PaletteAction::ToggleSubfolders);
        assert!(!state.include_subfolders);
        apply_palette_action(&mut state, PaletteAction::ToggleSubfolders);
        assert!(state.include_subfolders);
    }

    #[test]
    fn folder_results_jump_through_open_folder_generic() {
        let mut state = DesktopState {
            folders: vec![folder(7, "Deep", false, 2)],
            ..DesktopState::default()
        };
        apply_palette_action(&mut state, PaletteAction::Folder(FolderId(7)));
        assert_eq!(state.active_folder, Some(FolderId(7)));
        assert_eq!(state.active_view, ActiveView::SetDetail);
        assert!(state.sidebar_expanded.contains(&FolderId(7)));
        assert!(state.can_navigate_back(), "the jump is recorded in history");
    }

    #[test]
    fn tag_and_smart_folder_results_filter_the_library() {
        let mut state = DesktopState::default();
        state.tag_catalog.insert(
            TagId(5),
            crate::state::TagDisplayInfo {
                name: "Sunset".to_string(),
                group: "General".to_string(),
            },
        );
        apply_palette_action(&mut state, PaletteAction::Tag(TagId(5)));
        assert_eq!(state.filter.tags, vec![TagPredicate::Has(TagId(5))]);
        assert_eq!(state.active_view, ActiveView::AllItems);

        let preset_id = state.smart_folders[0].id.clone();
        apply_palette_action(&mut state, PaletteAction::SmartFolder(0));
        assert_eq!(state.active_smart_folder, Some(preset_id));
    }

    #[test]
    fn duplicates_command_opens_the_duplicate_finder() {
        let mut state = DesktopState::default();
        apply_palette_action(&mut state, PaletteAction::OpenDuplicates);
        assert_eq!(state.active_view, ActiveView::Duplicates);
    }

    #[test]
    fn pair_command_opens_the_pairing_modal_and_closes_the_palette() {
        let mut state = DesktopState {
            command_palette_open: true,
            ..DesktopState::default()
        };
        apply_palette_action(&mut state, PaletteAction::PairMobile);
        assert!(state.pairing_modal_open);
        assert!(!state.command_palette_open);
    }

    #[test]
    fn save_smart_folder_command_opens_the_editor_with_a_draft_name() {
        let mut state = DesktopState {
            command_palette_open: true,
            filter_popover_open: true,
            ..DesktopState::default()
        };
        apply_palette_action(&mut state, PaletteAction::SaveSmartFolder);
        assert!(state.smart_folder_editor_open);
        assert!(!state.command_palette_open);
        assert!(!state.filter_popover_open);
        assert_eq!(state.smart_folder_draft_name, "Smart Folder");
        assert_eq!(state.smart_folder_draft_edit.text, "Smart Folder");
    }

    #[test]
    fn toggle_fullscreen_action_flips_the_window_state() {
        let mut state = DesktopState::default();
        assert!(!state.viewer_fullscreen);
        apply_palette_action(&mut state, PaletteAction::ToggleFullscreen);
        assert!(state.viewer_fullscreen);
        apply_palette_action(&mut state, PaletteAction::ToggleFullscreen);
        assert!(!state.viewer_fullscreen);
    }

    #[test]
    fn empty_palette_shows_commands_and_scrolls_to_folders() {
        let mut rt = runtime(palette_state());
        rt.frame(0.0);
        let (well, _) = rt.presented("palette-results").expect("results well");
        let max = MAX_VISIBLE_RESULTS as f32 * (PALETTE_ROW_HEIGHT + 2.0) + 10.0;
        assert!(
            well[3] <= max + 0.5,
            "the well caps at {max}pt, got {}",
            well[3]
        );
        assert!(rt.presented("palette-result-0").is_some());
    }

    // ── Textbox centring ─────────────────────────────────────────────────────────────────

    /// The focused field's caret line must sit on the field's own vertical centre line, which
    /// is exactly where its placeholder and typed text are drawn: an un-centred field hugs the
    /// top edge and puts the caret above the middle.
    fn assert_field_text_centred(rt: &Runtime<DesktopState>, key: &str) {
        let element = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element keyed {key:?}"));
        let caret = element
            .caret
            .unwrap_or_else(|| panic!("{key} is not focused, so it has no caret"));
        let field_mid = element.rect[1] + element.rect[3] / 2.0;
        let caret_mid = caret[1] + caret[3] / 2.0;
        assert!(
            (field_mid - caret_mid).abs() <= 1.0,
            "{key} draws its text {:.2}pt off the field's centre line",
            caret_mid - field_mid
        );
    }

    #[test]
    fn palette_query_field_is_a_fixed_height_centred_input() {
        let mut rt = runtime(palette_state());
        rt.frame(0.0);
        let (input, _) = rt.presented("palette-input").expect("query field");
        assert_eq!(input[3], 28.0, "the query field is a fixed 28pt box");
        let (wrap, _) = rt.presented("palette-input-wrap").expect("header row");
        let input_mid = input[1] + input[3] / 2.0;
        let wrap_mid = wrap[1] + wrap[3] / 2.0;
        assert!(
            (input_mid - wrap_mid).abs() <= 0.5,
            "the field sits {:.2}pt off the header's centre line",
            input_mid - wrap_mid
        );
        assert_field_text_centred(&rt, "palette-input");
    }

    // ── Filter popover: rich controls ────────────────────────────────────────────────────

    #[test]
    fn filter_popovers_contain_all_of_their_content() {
        use crate::filter_ui::FilterKind as K;
        let mut bad: Vec<String> = Vec::new();
        for (kind, last) in [
            (K::Tags, "filter-tag-clear"),
            (K::Folder, "filter-folder-clear"),
            (K::Types, "filter-types-clear"),
            (K::Camera, "filter-exif-clear"),
            (K::Color, "filter-color-clear"),
            (K::Add, "filter-save-smart"),
            (K::Size, "filter-size-clear"),
        ] {
            let mut state = filter_state_on(kind);
            for id in 1..=8u32 {
                state.tag_catalog.insert(
                    phoenix_core::TagId(id),
                    crate::state::TagDisplayInfo {
                        name: format!("tag {id}"),
                        group: String::new(),
                    },
                );
            }
            state.show_filter_page(kind);
            let mut rt = runtime(state);
            rt.frame(0.0);
            rt.frame(1.0);
            let panel = rt.presented("filter-popover").expect("popover").0;
            let button = rt
                .presented(last)
                .unwrap_or_else(|| panic!("{kind:?}: {last}"))
                .0;
            if button[1] + button[3] > panel[1] + panel[3] - 8.0 {
                bad.push(format!(
                    "{kind:?}: {last} bottom {} vs panel bottom {}",
                    button[1] + button[3],
                    panel[1] + panel[3]
                ));
            }
        }
        assert!(bad.is_empty(), "{bad:?}");
    }

    #[test]
    fn every_filter_page_draws_its_controls() {
        use crate::filter_ui::FilterKind as K;
        let pages: [(K, &[&str]); 15] = [
            (
                K::Add,
                &[
                    "filter-add-list",
                    "filter-unseen",
                    "filter-favourite",
                    "filter-untagged",
                    "filter-subfolders",
                    "filter-save-smart",
                    "filter-clear",
                ],
            ),
            (
                K::Color,
                &[
                    "filter-colors",
                    "filter-palette",
                    "filter-hex",
                    "filter-tolerance-up",
                    "filter-color-clear",
                ],
            ),
            (
                K::Tags,
                &[
                    "filter-tag-search",
                    "filter-tag-any",
                    "filter-tag-all",
                    "filter-tag-clear",
                ],
            ),
            (K::Folder, &["filter-folder-search", "filter-folder-clear"]),
            (
                K::Shape,
                &[
                    "filter-shape-any",
                    "filter-orientation-portrait",
                    "filter-orientation-landscape",
                    "filter-orientation-square",
                    "filter-shape-panorama",
                    "filter-ratio-16-9",
                    "filter-ratio-min",
                    "filter-ratio-max",
                ],
            ),
            (
                K::Rating,
                &[
                    "filter-ratings",
                    "filter-exact-ratings",
                    "filter-star-0",
                    "filter-star-5",
                ],
            ),
            (
                K::Types,
                &[
                    "filter-kinds",
                    "filter-kind-image",
                    "filter-kind-video",
                    "filter-kind-animated",
                    "filter-kind-other",
                    "filter-types-clear",
                ],
            ),
            (
                K::DateAdded,
                &[
                    "filter-date-presets",
                    "filter-date-today",
                    "filter-date-from",
                    "filter-date-to",
                    "filter-date-clear",
                ],
            ),
            (
                K::DateModified,
                &["filter-date-presets", "filter-date-30d", "filter-date-from"],
            ),
            (
                K::Size,
                &[
                    "filter-size-small",
                    "filter-size-min",
                    "filter-size-max",
                    "filter-size-clear",
                ],
            ),
            (
                K::Dimensions,
                &[
                    "filter-dim-4k",
                    "filter-w-min",
                    "filter-h-max",
                    "filter-dim-clear",
                ],
            ),
            (
                K::Duration,
                &[
                    "filter-dur-short",
                    "filter-dur-min",
                    "filter-dur-max",
                    "filter-dur-clear",
                ],
            ),
            (
                K::Note,
                &[
                    "filter-kw-any",
                    "filter-kw-has",
                    "filter-kw-none",
                    "filter-kw-input",
                    "filter-kw-clear",
                ],
            ),
            (K::Url, &["filter-kw-has", "filter-kw-input"]),
            (
                K::Camera,
                &[
                    "filter-exif-camera",
                    "filter-exif-lens",
                    "filter-exif-iso-min",
                    "filter-exif-aperture-min",
                    "filter-exif-focal-min",
                    "filter-exif-shutter-min",
                    "filter-exif-clear",
                ],
            ),
        ];
        for (kind, keys) in pages {
            let mut rt = runtime(filter_state_on(kind));
            rt.frame(0.0);
            assert!(
                rt.presented("filter-close").is_some(),
                "{kind:?} has a close button"
            );
            for key in keys {
                assert!(rt.presented(key).is_some(), "{kind:?}: {key} is drawn");
            }
        }
        let mut rt = runtime(filter_state_on(K::Color));
        rt.frame(0.0);
        for bucket in ColorFilterBucket::ALL {
            assert!(
                rt.presented(&format!("filter-color-{}", bucket.key()))
                    .is_some(),
                "swatch for {} is drawn",
                bucket.label()
            );
        }
    }

    #[test]
    fn colour_swatches_toggle_the_colour_filter() {
        let mut rt = runtime(filter_state_on(crate::filter_ui::FilterKind::Color));
        rt.frame(0.0);
        assert_eq!(rt.state.active_color_filter, None);

        click(&mut rt, "filter-color-blue");
        assert_eq!(rt.state.active_color_filter, Some(ColorFilterBucket::Blue));
        click(&mut rt, "filter-color-red");
        assert_eq!(rt.state.active_color_filter, Some(ColorFilterBucket::Red));
        click(&mut rt, "filter-color-red");
        assert_eq!(
            rt.state.active_color_filter, None,
            "a second click clears it"
        );
    }

    #[test]
    fn media_type_and_extension_chips_toggle_their_filters() {
        let mut rt = runtime(filter_state_on(crate::filter_ui::FilterKind::Types));
        rt.frame(0.0);

        click(&mut rt, "filter-kind-other");
        assert_eq!(rt.state.filter.kinds, vec![MediaKind::Other]);

        click(&mut rt, "filter-ext-mp4");
        click(&mut rt, "filter-ext-pdf");
        assert_eq!(rt.state.filter.extensions, vec!["mp4", "pdf"]);

        click(&mut rt, "filter-ext-mp4");
        assert_eq!(rt.state.filter.extensions, vec!["pdf"]);
    }

    #[test]
    fn untagged_and_subfolder_switches_toggle() {
        let mut rt = runtime(filter_state());
        rt.frame(0.0);
        assert!(rt.state.include_subfolders);

        click(&mut rt, "filter-untagged");
        assert!(rt.state.untagged_only);
        click(&mut rt, "filter-subfolders");
        assert!(!rt.state.include_subfolders);
        click(&mut rt, "filter-untagged");
        assert!(!rt.state.untagged_only);
    }

    #[test]
    fn save_as_smart_folder_closes_the_popover_and_opens_the_editor() {
        let mut rt = runtime(filter_state());
        rt.frame(0.0);
        click(&mut rt, "filter-save-smart");
        assert!(!rt.state.filter_popover_open);
        assert!(rt.state.smart_folder_editor_open);
    }

    #[test]
    fn filter_popover_stays_inside_a_short_window() {
        let mut rt = Runtime::new(
            filter_state(),
            test_view,
            (900.0, 420.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let (popover, _) = rt.presented("filter-popover").expect("popover");
        assert!(
            popover[1] + popover[3] <= 420.0 + 0.5,
            "popover bottom {} stays inside a 420pt window",
            popover[1] + popover[3]
        );
    }

    // ── Pairing modal ────────────────────────────────────────────────────────────────────

    fn pairing_state(uri: Option<&str>) -> DesktopState {
        DesktopState {
            pairing_modal_open: true,
            pairing_uri: uri.map(str::to_string),
            ..DesktopState::default()
        }
    }

    const PAIR_URI: &str = "suzaku://pair?host=192.168.1.20&port=47120&token=abc123";

    #[test]
    fn pairing_modal_with_a_link_is_ready_and_copies_it() {
        let mut rt = runtime(pairing_state(Some(PAIR_URI)));
        rt.frame(0.0);

        let status = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("pairing-status-text"))
            .expect("status text");
        assert_eq!(status.text.as_deref(), Some("LAN Access Ready"));
        assert!(
            rt.elements()
                .into_iter()
                .all(|e| !e.text.as_deref().unwrap_or("").contains("abc123"))
        );
        assert!(rt.presented("pairing-copy-code").is_some());
        assert!(rt.presented("pairing-copy-address").is_none());

        let (panel, _) = rt.presented("pairing-modal").expect("modal panel");
        assert!((panel[2] - PAIRING_MODAL_WIDTH).abs() < 0.5);
        assert!(
            rt.presented("pairing-qr-card").is_some(),
            "QR code card is rendered when a pairing URI is present"
        );
        let (qr_rect, _) = rt
            .presented("pairing-qr-image")
            .expect("scannable QR code image");
        assert!(
            (qr_rect[2] - 180.0).abs() < 0.5 && (qr_rect[3] - 180.0).abs() < 0.5,
            "QR image keeps square 180x180pt geometry: {qr_rect:?}"
        );
        assert!(
            panel[1] + panel[3] <= 720.0,
            "pairing modal with QR code fits cleanly inside a 720pt tall window: {panel:?}"
        );

        click(&mut rt, "pairing-copy");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Copied pairing link for 2 minutes")
        );
    }

    #[test]
    fn pairing_copies_the_chosen_address_and_only_the_decoded_access_code() {
        use crate::state::{extract_pairing_url_param, pairing_access_code};
        let mut state = pairing_state(Some(
            "suzaku://pair?url=http://192.168.1.2:47120&token=ab%2Bcd%3D&name=Test",
        ));
        state.pairing_custom_url = "100.100.100.2".into();
        let uri = state.effective_pairing_uri().unwrap();
        assert_eq!(
            extract_pairing_url_param(&uri).as_deref(),
            Some("http://100.100.100.2:47120")
        );
        assert_eq!(pairing_access_code(&uri).as_deref(), Some("ab+cd="));
        assert_eq!(
            pairing_access_code("suzaku://pair?name=pc#&token=hidden"),
            None
        );
        assert_eq!(
            pairing_access_code("suzaku://pair?url=http://pc&token="),
            None
        );
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.frame(0.5);
        click(&mut rt, "pairing-copy-address");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Copied desktop address")
        );
        click(&mut rt, "pairing-copy-code");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Copied access code for 2 minutes")
        );
        assert!(rt.state.pairing_modal_open);
    }

    #[test]
    fn pairing_modal_without_a_link_explains_how_to_enable_lan_access() {
        let mut rt = runtime(pairing_state(None));
        rt.frame(0.0);

        let status = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("pairing-status-text"))
            .expect("status text");
        assert_eq!(status.text.as_deref(), Some("Suzaku Server offline"));
        // Inline Enable LAN Access toggle sits directly inside the modal (no tray-menu hunting!).
        assert!(rt.presented("pairing-toggle-lan").is_some());
        assert!(rt.presented("pairing-qr-image").is_none());
        assert!(rt.presented("pairing-copy-code").is_none());
        assert!(rt.presented("pairing-copy-address").is_none());
        assert!(
            rt.presented("pairing-copy").is_none(),
            "nothing to copy yet"
        );
        assert!(rt.presented("pairing-refresh").is_some());
    }

    #[test]
    fn pairing_modal_refresh_close_scrim_and_escape() {
        let mut rt = runtime(pairing_state(None));
        rt.frame(0.0);
        click(&mut rt, "pairing-refresh");
        assert!(rt.state.pairing_modal_open, "refresh keeps the modal open");

        click(&mut rt, "pairing-close");
        assert!(!rt.state.pairing_modal_open);

        let mut rt = runtime(pairing_state(Some(PAIR_URI)));
        rt.frame(0.0);
        click(&mut rt, "pairing-header-close");
        assert!(!rt.state.pairing_modal_open);

        let mut rt = runtime(pairing_state(None));
        rt.frame(0.0);
        rt.pointer_down(8.0, 8.0);
        rt.pointer_up(8.0, 8.0);
        rt.frame(0.0);
        assert!(!rt.state.pairing_modal_open, "a scrim press dismisses it");
    }

    // ── Smart Folder editor ──────────────────────────────────────────────────────────────

    fn editor_state() -> DesktopState {
        let mut state = DesktopState::default();
        state.filter.min_rating = Some(4);
        state.filter.kinds = vec![MediaKind::Image, MediaKind::Video];
        state.filter.unseen_only = true;
        state.filter.favourite_only = true;
        state.orientation_filter = Some(OrientationFilter::Portrait);
        open_smart_folder_editor(&mut state);
        state
    }

    #[test]
    fn filter_summary_describes_every_active_filter() {
        let state = editor_state();
        assert_eq!(
            filter_summary(&state),
            vec![
                "Rating: 4★ and up",
                "Media types: Image, Video",
                "Orientation: Portrait",
                "Unseen only",
                "Favorites only",
            ]
        );
        assert!(filter_summary(&DesktopState::default()).is_empty());
    }

    #[test]
    fn smart_folder_editor_shows_the_summary_and_a_centred_name_input() {
        let mut rt = runtime(editor_state());
        rt.frame(0.0);

        assert!(rt.presented("smart-folder-editor").is_some());
        assert!(rt.presented("smart-folder-summary-0").is_some());
        assert!(rt.presented("smart-folder-summary-4").is_some());
        let (wrap, _) = rt.presented("smart-folder-name-wrap").expect("name wrap");
        let (input, _) = rt.presented("smart-folder-name").expect("name input");
        let wrap_mid = wrap[1] + wrap[3] / 2.0;
        let input_mid = input[1] + input[3] / 2.0;
        assert!(
            (wrap_mid - input_mid).abs() <= 0.5,
            "the name input sits {:.2}pt off its box's centre",
            input_mid - wrap_mid
        );
        assert_field_text_centred(&rt, "smart-folder-name");
    }

    #[test]
    fn smart_folder_editor_without_filters_says_so() {
        let mut state = DesktopState::default();
        open_smart_folder_editor(&mut state);
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.presented("smart-folder-summary-empty").is_some());
    }

    #[test]
    fn save_smart_folder_saves_the_current_filters_and_closes() {
        let mut rt = runtime(editor_state());
        rt.frame(0.0);
        let before = rt.state.smart_folders.len();

        click(&mut rt, "smart-folder-save");

        assert!(!rt.state.smart_folder_editor_open);
        assert_eq!(rt.state.smart_folders.len(), before + 1);
        let saved = rt.state.smart_folders.last().expect("saved preset");
        assert_eq!(saved.name, "Smart Folder");
        assert_eq!(saved.min_rating, Some(4));
        assert_eq!(saved.kinds, vec![MediaKind::Image, MediaKind::Video]);
        assert!(saved.unseen_only && saved.favourites_only);
        assert_eq!(saved.orientation, Some(OrientationFilter::Portrait));
    }

    #[test]
    fn a_failed_smart_folder_save_keeps_the_editor_open() {
        let mut rt = runtime(editor_state());
        rt.frame(0.0);
        let before = rt.state.smart_folders.len();
        // Read-Only Mode refuses the write, like a failed library save.
        rt.state.prefs.read_only_mode = true;
        rt.invalidate();
        rt.frame(0.0);

        click(&mut rt, "smart-folder-save");

        assert!(rt.state.smart_folder_editor_open, "the draft is not lost");
        assert_eq!(rt.state.smart_folders.len(), before);
        assert!(
            !rt.state
                .status_toast
                .as_deref()
                .unwrap_or_default()
                .starts_with("Saved")
        );
    }

    #[test]
    fn typing_a_name_then_saving_uses_that_name() {
        let mut rt = runtime(editor_state());
        rt.frame(0.0);
        rt.key(KeyEvent {
            key: Key::Command('a'),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        rt.paste("Best portraits");
        rt.frame(0.0);
        assert_eq!(rt.state.smart_folder_draft_name, "Best portraits");

        click(&mut rt, "smart-folder-save");
        assert_eq!(
            rt.state.smart_folders.last().map(|p| p.name.as_str()),
            Some("Best portraits")
        );
    }

    #[test]
    fn empty_name_keeps_the_editor_open_and_cancel_discards() {
        let mut state = editor_state();
        state.smart_folder_draft_name.clear();
        state.smart_folder_draft_edit = TextEdit::default();
        let before = state.smart_folders.len();
        let mut rt = runtime(state);
        rt.frame(0.0);

        click(&mut rt, "smart-folder-save");
        assert!(
            rt.state.smart_folder_editor_open,
            "a blank name is not saved"
        );
        assert_eq!(rt.state.smart_folders.len(), before);

        click(&mut rt, "smart-folder-cancel");
        assert!(!rt.state.smart_folder_editor_open);
        assert_eq!(rt.state.smart_folders.len(), before);
    }

    #[test]
    fn retired_eagle_plugins_ui_is_gone_from_the_palette_surface() {
        for entry in rank_palette_matches("", &[], &[]) {
            let text = format!("{} {}", entry.title, entry.subtitle).to_lowercase();
            assert!(!text.contains("eagle"), "{text}");
        }
        // Native Suzaku plugins are exposed cleanly via Settings → Plugins.
        let plugin_hits = rank_palette_matches("plugins", &[], &[]);
        assert!(
            plugin_hits
                .iter()
                .any(|e| e.action == PaletteAction::OpenPlugins)
        );
    }

    #[test]
    fn library_commands_are_searchable_and_run_without_a_window() {
        let titles: Vec<&str> = QUICK_ACTIONS.iter().map(|spec| spec.title).collect();
        for expected in [
            "Import Files…",
            "Export Files…",
            "Export CSV…",
            "Export Markdown…",
            "Undo",
            "Redo",
            "Move Selection to Folder…",
            "Keyboard Shortcuts",
            "Open Trash",
            "Restore All from Trash",
            "Empty Trash…",
        ] {
            assert!(titles.contains(&expected), "missing command {expected:?}");
        }
        let mut state = DesktopState {
            command_palette_query: "csv".to_string(),
            ..DesktopState::default()
        };
        assert_eq!(
            rank_palette_entries(&state)[0].action,
            PaletteAction::ExportCsv
        );
        state.command_palette_query = "shortcuts".to_string();
        assert_eq!(
            rank_palette_entries(&state)[0].action,
            PaletteAction::ShowShortcuts
        );

        // Without a window handle the dialogs that need none open instead.
        apply_palette_action(&mut state, PaletteAction::ShowShortcuts);
        assert_eq!(state.dialog, Some(Dialog::Shortcuts));
        apply_palette_action(&mut state, PaletteAction::ImportFiles);
        assert_eq!(state.dialog, Some(Dialog::ImportPaths));
        apply_palette_action(&mut state, PaletteAction::EmptyTrash);
        assert_eq!(state.status_toast.as_deref(), Some("The Trash is empty"));
        apply_palette_action(&mut state, PaletteAction::Undo);
        assert_eq!(state.status_toast.as_deref(), Some("Nothing to undo"));
        apply_palette_action(&mut state, PaletteAction::QuickMove);
        assert_eq!(state.status_toast.as_deref(), Some("Select items first"));
        apply_palette_action(&mut state, PaletteAction::ExportCsv);
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Select items to export")
        );
        assert!(!state.command_palette_open);
    }

    #[test]
    fn every_modal_scrim_blurs_the_backdrop() {
        use rune::{Env, Runtime};
        for (setup, key) in [
            (
                (|s: &mut DesktopState| s.command_palette_open = true) as fn(&mut DesktopState),
                "command-palette",
            ),
            (
                |s: &mut DesktopState| s.pairing_modal_open = true,
                "pairing-modal-scrim",
            ),
            (
                |s: &mut DesktopState| s.smart_folder_editor_open = true,
                "smart-folder-editor-scrim",
            ),
            (
                |s: &mut DesktopState| s.dialog = Some(crate::dialogs::Dialog::Shortcuts),
                "dialog-scrim",
            ),
        ] {
            let mut state = DesktopState::default();
            setup(&mut state);
            let mut rt = Runtime::new(
                state,
                |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                    let theme = PhoenixTheme::for_mode(s.dark);
                    if s.command_palette_open {
                        command_palette_view(s, &theme, cx)
                    } else if s.pairing_modal_open {
                        pairing_modal_view(s, &theme, cx)
                    } else if s.smart_folder_editor_open {
                        smart_folder_editor_view(s, &theme, cx)
                    } else {
                        crate::dialogs::dialog_view(s, &theme, cx)
                    }
                },
                (1280.0, 800.0),
                Env::new(true, 1.0),
            );
            rt.frame(0.0);
            let scrim = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} mounted"));
            assert_eq!(scrim.backdrop_blur, MODAL_BACKDROP_BLUR, "{key}");
        }
    }

    #[test]
    fn clicks_inside_a_modal_panel_keep_it_open_and_outside_clicks_close_it() {
        use rune::{Env, Runtime};
        type Open = fn(&DesktopState) -> bool;
        type Setup = fn(&mut DesktopState);
        type Case = (Setup, Open, &'static str);
        let cases: [Case; 4] = [
            (
                |s| s.command_palette_open = true,
                |s| s.command_palette_open,
                "command-palette-panel",
            ),
            (
                |s| s.pairing_modal_open = true,
                |s| s.pairing_modal_open,
                "pairing-modal",
            ),
            (
                |s| s.smart_folder_editor_open = true,
                |s| s.smart_folder_editor_open,
                "smart-folder-editor",
            ),
            (
                |s| s.dialog = Some(crate::dialogs::Dialog::Shortcuts),
                |s| s.dialog.is_some(),
                "dialog-panel",
            ),
        ];
        for (setup, is_open, panel_key) in cases {
            let mut state = DesktopState::default();
            setup(&mut state);
            let mut rt = Runtime::new(
                state,
                |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                    let theme = PhoenixTheme::for_mode(s.dark);
                    if s.command_palette_open {
                        command_palette_view(s, &theme, cx)
                    } else if s.pairing_modal_open {
                        pairing_modal_view(s, &theme, cx)
                    } else if s.smart_folder_editor_open {
                        smart_folder_editor_view(s, &theme, cx)
                    } else if s.dialog.is_some() {
                        crate::dialogs::dialog_view(s, &theme, cx)
                    } else {
                        rune::el()
                    }
                },
                (1280.0, 800.0),
                Env::new(true, 1.0),
            );
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
            let [x, y, _, h] = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(panel_key) && !e.exiting)
                .unwrap_or_else(|| panic!("{panel_key} mounted"))
                .rect;
            // A blank pixel inside the panel border (bottom-left corner, clear of controls).
            let (ix, iy) = (x + 3.0, y + h - 3.0);
            rt.pointer_move(ix, iy);
            rt.pointer_down(ix, iy);
            rt.pointer_up(ix, iy);
            rt.frame(0.0);
            assert!(
                is_open(&rt.state),
                "{panel_key}: inside click keeps it open"
            );
            rt.pointer_move(4.0, 4.0);
            rt.pointer_down(4.0, 4.0);
            rt.pointer_up(4.0, 4.0);
            rt.frame(0.0);
            assert!(!is_open(&rt.state), "{panel_key}: outside click closes it");
        }
    }

    #[test]
    fn the_import_and_sync_entries_name_no_app() {
        for spec in QUICK_ACTIONS.iter().filter(|spec| {
            matches!(
                spec.action,
                PaletteAction::SyncFromApp | PaletteAction::ImportFromApp
            )
        }) {
            let shown = format!("{} {}", spec.title, spec.subtitle).to_lowercase();
            assert!(!shown.contains("eagle"), "{}", spec.title);
            assert!(spec.title.ends_with("Another App…"), "{}", spec.title);
        }
        let mut state = palette_state();
        state.open_dialog(Dialog::ImportSources);
        state.command_palette_open = true;
        apply_palette_action(&mut state, PaletteAction::SyncFromApp);
        assert_eq!(state.dialog, Some(Dialog::SyncSources));
        apply_palette_action(&mut state, PaletteAction::ImportFromApp);
        assert_eq!(state.dialog, Some(Dialog::ImportSources));
    }

    #[test]
    fn sync_from_eagle_is_offered_only_with_an_adopted_eagle_library() {
        let mut state = palette_state();
        state.set_command_palette_query("sync eagle");
        assert!(
            !rank_palette_entries(&state)
                .iter()
                .any(|e| e.action == PaletteAction::SyncFromApp),
            "no adopted Eagle library"
        );
        state.live_library = Some(crate::state::test_adopted_eagle_library("palette"));
        let ranked = rank_palette_entries(&state);
        assert_eq!(
            ranked[0].action,
            PaletteAction::SyncFromApp,
            "cache sees the library change"
        );
        assert_eq!(ranked[0].title, "Sync from Another App…");

        let mut rt = runtime(state);
        rt.frame(0.0);
        key(&mut rt, Key::Enter);
        assert!(!rt.state.command_palette_open, "runs and closes");
        assert_eq!(
            rt.state.dialog,
            Some(Dialog::SyncSources),
            "opens the source list"
        );
    }

    #[test]
    fn palette_ranking_matches_reference_oracle_across_empty_unicode_fuzzy_and_ties() {
        let mut state = DesktopState {
            folders: vec![
                folder(10, "Zebra", true, 1),
                folder(11, "Alpha", false, 2),
                folder(12, "トウキョウ", false, 5),
                folder(13, "tokyo-street", false, 3),
                folder(14, "alpha", false, 4),
                folder(15, "Beta-Sunset", false, 1),
                folder(16, "Gamma", true, 9),
                folder(17, "Delta", false, 0),
                folder(18, "Epsilon", false, 1),
                folder(19, "Ａｒｔｗｏｒｋ", false, 2),
                folder(20, "Tokyo Subsequence Map", false, 6),
            ],
            folder_data_revision: 1,
            ..DesktopState::default()
        };

        for (id, name) in [
            (1, "alpha"),
            (2, "sunset"),
            (3, "とうきょう"),
            (4, "artwork"),
            (5, "tsm-tag"),
            (6, "theme"),
        ] {
            state.tag_catalog.insert(
                TagId(id),
                crate::state::TagDisplayInfo {
                    name: name.to_string(),
                    group: String::new(),
                },
            );
        }
        state.tags_browser_rev = 1;
        state.set_window_items(vec![
            item(100, "Alpha_Cover", "png"),
            item(101, "tokyo_night", "jpg"),
            item(102, "tsm_shot", "webp"),
        ]);

        let smart: Vec<(usize, String)> = state
            .smart_folders
            .iter()
            .enumerate()
            .map(|(i, p)| (i, p.name.clone()))
            .collect();
        let mut tags: Vec<(TagId, String)> = state
            .tag_catalog
            .iter()
            .map(|(id, info)| (*id, info.name.clone()))
            .collect();
        tags.sort_by_key(|(id, _)| id.0);
        let resident: Vec<&ItemSummary> = state.store.resident().collect();

        // Reference brute-force oracle matching the exact original ranking semantics.
        let reference = |query: &str| -> Vec<PaletteEntry> {
            let needle = fold_unicode(query.trim());
            let quick_actions = QUICK_ACTIONS.iter().filter(|spec| {
                !matches!(
                    spec.action,
                    PaletteAction::SyncFromApp | PaletteAction::SyncToEagle
                )
            });
            if needle.is_empty() {
                let mut out = Vec::new();
                for (i, spec) in quick_actions.enumerate() {
                    out.push(PaletteEntry {
                        title: spec.title.to_string(),
                        subtitle: spec.subtitle.to_string(),
                        kind: PaletteEntryKind::Action,
                        action: spec.action,
                        score: 10_000 - i as i32,
                    });
                }
                for (i, (index, name)) in smart.iter().enumerate() {
                    out.push(smart_folder_entry(*index, name, 9_500 - i as i32));
                }
                let mut ordered: Vec<&Folder> = state.folders.iter().collect();
                ordered.sort_by_cached_key(|f| (!f.pinned, fold_unicode(&f.name), f.id.0));
                for (i, f) in ordered.iter().take(EMPTY_QUERY_FOLDERS).enumerate() {
                    out.push(folder_entry(f, 9_000 - i as i32));
                }
                return out;
            }
            let mut out = Vec::new();
            for f in &state.folders {
                if let Some(s) = match_score(&fold_unicode(&f.name), &needle) {
                    out.push(folder_entry(
                        f,
                        s + KIND_BONUS_FOLDER + if f.pinned { 20 } else { 0 },
                    ));
                }
            }
            for (idx, name) in &smart {
                if let Some(s) = match_score(&fold_unicode(name), &needle) {
                    out.push(smart_folder_entry(*idx, name, s + KIND_BONUS_SMART));
                }
            }
            for it in &resident {
                if let Some(s) = match_score(&fold_unicode(&it.name), &needle) {
                    out.push(PaletteEntry {
                        title: it.name.clone(),
                        subtitle: it.ext.to_uppercase(),
                        kind: PaletteEntryKind::Item,
                        action: PaletteAction::Item(it.id),
                        score: s + KIND_BONUS_ITEM,
                    });
                }
            }
            for (tid, name) in &tags {
                if let Some(s) = match_score(&fold_unicode(name), &needle) {
                    out.push(PaletteEntry {
                        title: name.clone(),
                        subtitle: "Tag".to_string(),
                        kind: PaletteEntryKind::Tag,
                        action: PaletteAction::Tag(*tid),
                        score: s + KIND_BONUS_TAG,
                    });
                }
            }
            for spec in quick_actions {
                let ts = substring_score_with_len(
                    &fold_unicode(spec.title),
                    &needle,
                    needle.chars().count() as i32,
                );
                let ks = if ts.is_none() {
                    fold_unicode(spec.keywords)
                        .find(&needle)
                        .map(|pos| 460 - (pos as i32).min(60))
                } else {
                    None
                };
                if let Some(s) = ts.or(ks) {
                    out.push(PaletteEntry {
                        title: spec.title.to_string(),
                        subtitle: spec.subtitle.to_string(),
                        kind: PaletteEntryKind::Action,
                        action: spec.action,
                        score: s + KIND_BONUS_ACTION,
                    });
                }
            }
            out.sort_by(|a, b| {
                b.score
                    .cmp(&a.score)
                    .then(a.kind.rank().cmp(&b.kind.rank()))
                    .then_with(|| fold_unicode(&a.title).cmp(&fold_unicode(&b.title)))
                    .then(a.id_order().cmp(&b.id_order()))
            });
            out.truncate(MAX_RESULTS);
            out
        };

        for q in [
            "",
            "   ",
            "alpha",
            "sunset",
            "とうきょう",
            "artwork",
            "tsm",
            "theme",
            "a",
            "zzzzzz",
        ] {
            state.command_palette_query = q.to_string();
            let expected = reference(q);
            assert_eq!(
                rank_palette_entries(&state),
                expected,
                "indexed rank_palette_entries diverged for query {q:?}"
            );
            assert_eq!(
                rank_with_extras(q, &state.folders, &resident, &tags, &smart, false),
                expected,
                "rank_with_extras diverged for query {q:?}"
            );
        }
    }

    #[test]
    fn palette_pre_folded_index_reuses_across_keystrokes_on_50k_candidates_and_invalidates_cleanly()
    {
        reset_palette_index_counters();

        const N_FOLDERS: u32 = 30_000;
        const N_TAGS: u32 = 25_000;
        let mut state = DesktopState {
            folders: (0..N_FOLDERS)
                .map(|i| {
                    folder(
                        i + 1,
                        &if i == 12_345 {
                            "Keystone-Storyboard".to_string()
                        } else if i % 500 == 0 {
                            format!("Archive-{i:05}-Concept")
                        } else {
                            format!("Project-Folder-{i:05}")
                        },
                        i == 29_999,
                        i % 7,
                    )
                })
                .collect(),
            folder_data_revision: 1,
            ..DesktopState::default()
        };

        for i in 0..N_TAGS {
            state.tag_catalog.insert(
                TagId(i + 1),
                crate::state::TagDisplayInfo {
                    name: if i == 19_876 {
                        "keystone-palette-tag".to_string()
                    } else {
                        format!("tag-category-{i:05}")
                    },
                    group: String::new(),
                },
            );
        }
        state.tags_browser_rev = 1;

        // 1. Empty query selects top 6 (pinned folder first) without sorting all 30k folders.
        state.command_palette_query.clear();
        let empty = rank_palette_entries(&state);
        let first_folder = empty
            .iter()
            .find(|e| e.kind == PaletteEntryKind::Folder)
            .expect("top folder present");
        assert_eq!(first_folder.action, PaletteAction::Folder(FolderId(30_000)));
        assert_eq!(
            empty
                .iter()
                .filter(|e| e.kind == PaletteEntryKind::Folder)
                .count(),
            EMPTY_QUERY_FOLDERS
        );
        // Empty query didn't even need to build the tag index yet.
        assert_eq!(palette_index_rebuild_counts(), (1, 0));

        // 2. Typing a multi-keystroke sequence builds the tag index ONCE and never re-folds
        // the 55k folder+tag candidates on subsequent keystrokes.
        let started = std::time::Instant::now();
        for q in ["k", "ke", "key", "keys", "keyst", "keystone", "zz_no_match"] {
            state.command_palette_query = q.to_string();
            let hits = rank_palette_entries(&state);
            if q == "keystone" {
                assert!(hits.len() <= MAX_RESULTS);
                assert_eq!(
                    hits[0].action,
                    PaletteAction::Folder(FolderId(12_346)),
                    "exact prefix folder ranks first"
                );
                assert!(
                    hits.iter()
                        .any(|e| e.action == PaletteAction::Tag(TagId(19_877))),
                    "matching tag surfaces in top results"
                );
            } else if q == "zz_no_match" {
                assert!(hits.is_empty());
            }
        }
        let elapsed = started.elapsed();
        assert_eq!(
            palette_index_rebuild_counts(),
            (1, 1),
            "keystrokes must reuse the pre-folded folder and tag caches without re-folding"
        );
        // Generous ceiling even in unoptimized debug builds (was multi-second before caching).
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "7 keystrokes over 55k candidates took {elapsed:?}"
        );

        // 3. Mutating folders or tags bumps revision and cleanly invalidates only the changed cache.
        state.folders[0].name = "Keystone-Brand-New".to_string();
        state.folder_data_revision += 1;
        state.command_palette_query = "keystone-brand".to_string();
        let updated = rank_palette_entries(&state);
        assert_eq!(updated[0].action, PaletteAction::Folder(FolderId(1)));
        assert_eq!(palette_index_rebuild_counts(), (2, 1));

        state.tag_catalog.insert(
            TagId(99_999),
            crate::state::TagDisplayInfo {
                name: "keystone-fresh-tag".to_string(),
                group: String::new(),
            },
        );
        state.tags_browser_rev += 1;
        state.command_palette_query = "keystone-fresh".to_string();
        let updated_tag = rank_palette_entries(&state);
        assert_eq!(updated_tag[0].action, PaletteAction::Tag(TagId(99_999)));
        assert_eq!(palette_index_rebuild_counts(), (2, 2));
    }
}
