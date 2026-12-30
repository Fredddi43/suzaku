//! Quick Switcher: a centred modal for jumping to any folder, tag or Smart Folder without the
//! sidebar (`Ctrl+J`, the header button or the command palette).
//!
//! The panel has a search field, a **Folders | Tags | Smart Folders** tab strip (`Tab` /
//! `Shift+Tab` or a click), a scrolling list and a key-hint footer.
//!
//! * **Folders** lists the whole folder tree with indentation and the parent's name dimmed on
//!   the right. A query keeps every matching folder plus its ancestors (as dimmed context).
//!   The flattened index is built once per folder revision and the list is virtualized, so a
//!   54k-folder library stays instant.
//! * **Tags** lists every tag with its item count and tag-group colour. Clicking a tag toggles
//!   it in the *same* `DesktopState::filter.tags` the header filter bar edits, and the active
//!   tag filter is shown on top as editable chips (remove, include ⇄ exclude, Any / All).
//! * **Smart Folders** lists the saved presets; Enter or a click applies one.
//!
//! The pure parts (folder index, filtering, tag-filter editing) are plain functions so they can
//! be unit-tested without a window.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use phoenix_core::{Folder, FolderId, TagId, TagPredicate};
use rune::{
    Color, Cx, El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, el, icon, row, text, text_input,
};

use crate::assets;
use crate::command_palette::{MODAL_BACKDROP_BLUR, fold_unicode, scrim, shadow_color, with_alpha};
use crate::sidebar::{VisibleFolderRow, flatten_visible_folder_rows};
use crate::state::{DesktopState, ToastFilterLink};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_CONTROL_MEDIUM, TYPE_META_MEDIUM, TYPE_MICRO,
    TYPE_MICRO_CONTROL, TYPE_MICRO_TABULAR, tag_pill_palette,
};

/// Panel width in points.
const PANEL_WIDTH: f32 = 640.0;
/// Narrowest the panel may shrink to in a very small window.
const PANEL_MIN_WIDTH: f32 = 300.0;
/// Margin kept between the panel and the window edges.
const WINDOW_MARGIN: f32 = 16.0;
/// Height of one list row.
const ROW_HEIGHT: f32 = 30.0;
/// Rows visible before the list scrolls.
const VISIBLE_ROWS: usize = 11;
/// Rows moved by Page Up / Page Down.
const PAGE_ROWS: usize = 9;
/// Longest query the field accepts.
const MAX_QUERY_LEN: usize = 80;
/// Minimum height of the active-tag-filter strip (one chip row plus padding).
const CHIP_STRIP_HEIGHT: f32 = 40.0;
/// Indent per folder depth level, and the deepest level that still indents.
const FOLDER_INDENT: f32 = 14.0;
const MAX_INDENT_LEVELS: u32 = 12;

/// Stable element keys.
pub(crate) const INPUT_KEY: &str = "quick-switcher-input";
const LIST_KEY: &str = "quick-switcher-list";

const NO_PARENT: u32 = u32::MAX;

// ── State ──────────────────────────────────────────────────────────────────────────────────

/// The three tabs of the switcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SwitcherTab {
    #[default]
    Folders,
    Tags,
    SmartFolders,
}

impl SwitcherTab {
    pub const ALL: [SwitcherTab; 3] = [Self::Folders, Self::Tags, Self::SmartFolders];

    pub fn label(self) -> &'static str {
        match self {
            Self::Folders => "Folders",
            Self::Tags => "Tags",
            Self::SmartFolders => "Smart Folders",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Folders => "folders",
            Self::Tags => "tags",
            Self::SmartFolders => "smart",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Folders => Self::Tags,
            Self::Tags => Self::SmartFolders,
            Self::SmartFolders => Self::Folders,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Folders => Self::SmartFolders,
            Self::Tags => Self::Folders,
            Self::SmartFolders => Self::Tags,
        }
    }
}

/// Item counts per tag and tag-group colours, loaded off the UI thread.
#[derive(Debug, Default)]
pub struct TagStats {
    pub counts: HashMap<TagId, u32>,
    /// Tag-group name → custom `#rrggbb` colour.
    pub group_colors: HashMap<String, String>,
    /// `DesktopState::tags_browser_rev` the stats were computed for.
    pub rev: u64,
    /// The database `data_version` they were read at (any later write makes them stale).
    pub dv: i64,
    /// Read from SQLite because the catalog was cold: refreshed once the catalog is warm.
    pub cold: bool,
}

/// Everything the switcher keeps in `DesktopState` (one field).
#[derive(Clone, Default)]
pub struct QuickSwitcher {
    pub open: bool,
    pub tab: SwitcherTab,
    pub edit: TextEdit,
    pub query: String,
    /// Highlighted row of the current tab's displayed list.
    pub selected: usize,
    pub tag_stats: Option<Arc<TagStats>>,
    pub tag_stats_loading: bool,
}

impl DesktopState {
    /// Opens the switcher on `tab` with an empty query, closing every other overlay.
    pub fn open_quick_switcher(&mut self, tab: SwitcherTab) {
        self.command_palette_open = false;
        self.filter_popover_open = false;
        self.crumb_popover_open = false;
        self.search_autocomplete_open = false;
        self.pairing_modal_open = false;
        self.smart_folder_editor_open = false;
        self.smart_folder_clear_confirm = false;
        self.library_switcher_open = false;
        let qs = &mut self.quick_switcher;
        qs.open = true;
        qs.tab = tab;
        qs.edit = TextEdit::default();
        qs.query.clear();
        self.ensure_tag_stats();
        self.reset_switcher_selection();
    }

    pub fn close_quick_switcher(&mut self) {
        self.quick_switcher.open = false;
    }

    /// `Ctrl+J`: opens the switcher, or closes it when it is already open.
    pub fn toggle_quick_switcher(&mut self) {
        if self.quick_switcher.open {
            self.close_quick_switcher();
        } else {
            self.open_quick_switcher(SwitcherTab::Folders);
        }
    }

    /// Starts (once per tag revision) the off-thread load of tag counts and group colours.
    pub fn ensure_tag_stats(&mut self) {
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let rev = self.tags_browser_rev;
        let qs = &mut self.quick_switcher;
        // Tagging changes counts without bumping `rev`: the database data version catches it.
        if qs
            .tag_stats
            .as_ref()
            .is_some_and(|s| lib.tag_stats_are_current(s, rev))
            || qs.tag_stats_loading
        {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            qs.tag_stats = Some(Arc::new(lib.tag_stats(rev)));
            return;
        };
        qs.tag_stats_loading = true;
        let inbox = Arc::clone(&self.aux_inbox);
        let spawned = std::thread::Builder::new()
            .name("suzaku-tag-stats".into())
            .spawn(move || {
                let stats = Arc::new(lib.tag_stats(rev));
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(crate::state::AuxDelivery::TagStats(stats));
                waker();
            });
        if spawned.is_err() {
            self.quick_switcher.tag_stats_loading = false;
        }
    }

    /// Applies a finished [`TagStats`] load.
    pub fn apply_tag_stats(&mut self, stats: Arc<TagStats>) {
        self.quick_switcher.tag_stats_loading = false;
        let stale = stats.rev != self.tags_browser_rev;
        // The list re-sorts by count when stats land: keep the highlight on the same tag.
        let pinned = (self.quick_switcher.open && self.quick_switcher.tab == SwitcherTab::Tags)
            .then(|| {
                let list = tag_list(self);
                list.display
                    .get(self.quick_switcher.selected)
                    .map(|&i| list.rows[i as usize].id)
            })
            .flatten();
        self.quick_switcher.tag_stats = Some(stats);
        if self.tag_popup.target.is_some() {
            self.refresh_tag_popup_cache();
        }
        if let Some(tag) = pinned {
            let list = tag_list(self);
            self.quick_switcher.selected = list
                .display
                .iter()
                .position(|&i| list.rows[i as usize].id == tag)
                .unwrap_or(0);
        }
        if stale && self.quick_switcher.open {
            self.ensure_tag_stats();
        }
    }

    /// Puts the highlight on the first real result of the current tab's list.
    fn reset_switcher_selection(&mut self) {
        self.quick_switcher.selected = match self.quick_switcher.tab {
            SwitcherTab::Folders => folder_list(self).first_match,
            _ => 0,
        };
    }

    fn switcher_len(&self) -> usize {
        match self.quick_switcher.tab {
            SwitcherTab::Folders => folder_list(self).display.len(),
            SwitcherTab::Tags => tag_list(self).display.len(),
            SwitcherTab::SmartFolders => smart_folder_matches(self).len(),
        }
    }
}

// ── Folder index ───────────────────────────────────────────────────────────────────────────

/// The whole folder tree flattened once (fully expanded, in sidebar order), with folded names
/// for matching and parent links for ancestor context.
pub struct FolderIndex {
    pub rows: Vec<VisibleFolderRow>,
    pub folded: Vec<String>,
    /// Row index of each row's parent, [`NO_PARENT`] for roots.
    pub parent: Vec<u32>,
}

/// Builds the [`FolderIndex`]: `O(n log n)` once per folder revision, iterative (no recursion).
pub fn build_folder_index(folders: &[Folder]) -> FolderIndex {
    let all: HashSet<FolderId> = folders.iter().map(|f| f.id).collect();
    let rows = flatten_visible_folder_rows(folders, &all, "");
    let mut parent = Vec::with_capacity(rows.len());
    // `path[d]` is the row index of the latest row seen at depth `d`.
    let mut path: Vec<u32> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let depth = r.depth as usize;
        path.truncate(depth);
        parent.push(if depth == 0 {
            NO_PARENT
        } else {
            path.get(depth - 1).copied().unwrap_or(NO_PARENT)
        });
        path.push(i as u32);
    }
    let folded = rows.iter().map(|r| fold_unicode(&r.name)).collect();
    FolderIndex {
        rows,
        folded,
        parent,
    }
}

/// One displayed folder row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayRow {
    pub idx: u32,
    /// `false` for an ancestor kept only as context for a matching descendant.
    pub is_match: bool,
}

/// The rows the Folders tab shows for one query.
pub struct FolderList {
    pub index: Rc<FolderIndex>,
    pub display: Vec<DisplayRow>,
    /// Position in `display` of the first real match.
    pub first_match: usize,
    /// Changes whenever the displayed rows change (never on selection moves).
    pub version: u64,
}

/// Splits a folded query into whitespace-separated terms.
fn query_terms(folded_query: &str) -> Vec<&str> {
    folded_query.split_whitespace().collect()
}

/// Filters `index` by `query`: every matching folder, plus its ancestors as context.
pub fn filter_folders(index: &Rc<FolderIndex>, query: &str, version_seed: u64) -> FolderList {
    let folded_query = fold_unicode(query.trim());
    let terms = query_terms(&folded_query);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (version_seed, &folded_query).hash(&mut hasher);
    let version = hasher.finish();
    if terms.is_empty() {
        return FolderList {
            display: (0..index.rows.len() as u32)
                .map(|idx| DisplayRow {
                    idx,
                    is_match: true,
                })
                .collect(),
            index: Rc::clone(index),
            first_match: 0,
            version,
        };
    }
    let n = index.rows.len();
    let mut is_match = vec![false; n];
    let mut keep = vec![false; n];
    for (i, folded) in index.folded.iter().enumerate() {
        if terms.iter().all(|t| folded.contains(t)) {
            is_match[i] = true;
            let mut cur = i as u32;
            // Walk up until an already-kept ancestor: amortised O(n) over all matches.
            while cur != NO_PARENT && !keep[cur as usize] {
                keep[cur as usize] = true;
                cur = index.parent[cur as usize];
            }
        }
    }
    let display: Vec<DisplayRow> = (0..n)
        .filter(|&i| keep[i])
        .map(|i| DisplayRow {
            idx: i as u32,
            is_match: is_match[i],
        })
        .collect();
    let first_match = display.iter().position(|d| d.is_match).unwrap_or(0);
    FolderList {
        index: Rc::clone(index),
        display,
        first_match,
        version,
    }
}

#[derive(PartialEq, Eq, Clone)]
struct FolderKey {
    revision: u64,
    /// [`DesktopState::folder_tree_revision`]: bumped by every sidebar-row edit, including the
    /// ones that rename or reparent in place without touching the data revision.
    tree_revision: u64,
    folders_ptr: usize,
    folders_len: usize,
}

/// The cached [`FolderList`] for the open query. The flattened index is rebuilt only when the
/// folder tree changes, the filtered list only when the query changes.
pub fn folder_list(state: &DesktopState) -> Rc<FolderList> {
    type IndexSlot = Option<(FolderKey, Rc<FolderIndex>)>;
    type ListSlot = Option<(FolderKey, String, Rc<FolderList>)>;
    thread_local! {
        static INDEX: RefCell<IndexSlot> = const { RefCell::new(None) };
        static LIST: RefCell<ListSlot> = const { RefCell::new(None) };
    }
    let key = FolderKey {
        revision: state.folder_data_revision,
        tree_revision: state.folder_tree_revision,
        folders_ptr: state.folders.as_ptr() as usize,
        folders_len: state.folders.len(),
    };
    let query = state.quick_switcher.query.clone();
    if let Some(hit) = LIST.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(k, q, _)| *k == key && *q == query)
            .map(|(_, _, l)| Rc::clone(l))
    }) {
        return hit;
    }
    let index = INDEX
        .with(|c| {
            c.borrow()
                .as_ref()
                .filter(|(k, _)| *k == key)
                .map(|(_, i)| Rc::clone(i))
        })
        .unwrap_or_else(|| {
            let built = Rc::new(build_folder_index(&state.folders));
            INDEX.with(|c| *c.borrow_mut() = Some((key.clone(), Rc::clone(&built))));
            built
        });
    let seed = (key.revision ^ ((key.folders_ptr as u64).rotate_left(17))) ^ key.folders_len as u64;
    let list = Rc::new(filter_folders(&index, &query, seed));
    LIST.with(|c| *c.borrow_mut() = Some((key, query, Rc::clone(&list))));
    list
}

// ── Tag list ───────────────────────────────────────────────────────────────────────────────

/// One tag of the Tags tab.
pub struct TagRow {
    pub id: TagId,
    pub name: String,
    pub folded: String,
    pub group: String,
    pub group_folded: String,
    /// `None` while the counts are still loading (or without a live library).
    pub count: Option<u32>,
}

/// The tags the Tags tab shows for one query.
pub struct TagList {
    pub rows: Rc<Vec<TagRow>>,
    pub display: Vec<u32>,
    pub stats: Option<Arc<TagStats>>,
    pub version: u64,
}

/// Builds the sorted tag rows: most used first, then by name.
pub fn build_tag_rows(
    catalog: &HashMap<TagId, crate::state::TagDisplayInfo>,
    stats: Option<&TagStats>,
) -> Vec<TagRow> {
    let mut rows: Vec<TagRow> = catalog
        .iter()
        .map(|(id, info)| TagRow {
            id: *id,
            folded: fold_unicode(&info.name),
            group_folded: fold_unicode(&info.group),
            name: info.name.clone(),
            group: info.group.clone(),
            count: stats.map(|s| s.counts.get(id).copied().unwrap_or(0)),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.count
            .unwrap_or(0)
            .cmp(&a.count.unwrap_or(0))
            .then_with(|| a.folded.cmp(&b.folded))
            .then_with(|| a.id.0.cmp(&b.id.0))
    });
    rows
}

/// Indices of `rows` matching `query`, prefix matches first (stable otherwise).
pub fn filter_tag_rows(rows: &[TagRow], query: &str) -> Vec<u32> {
    let folded_query = fold_unicode(query.trim());
    let terms = query_terms(&folded_query);
    if terms.is_empty() {
        return (0..rows.len() as u32).collect();
    }
    let mut prefix = Vec::new();
    let mut rest = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if terms
            .iter()
            .all(|t| r.folded.contains(t) || r.group_folded.contains(t))
        {
            if r.folded.starts_with(terms[0]) {
                prefix.push(i as u32);
            } else {
                rest.push(i as u32);
            }
        }
    }
    prefix.extend(rest);
    prefix
}

#[derive(PartialEq, Eq, Clone)]
struct TagBaseKey {
    catalog_len: usize,
    tags_rev: u64,
    stats_ptr: usize,
}

fn tag_base_key(state: &DesktopState) -> TagBaseKey {
    TagBaseKey {
        catalog_len: state.tag_catalog.len(),
        tags_rev: state.tags_browser_rev,
        stats_ptr: state
            .quick_switcher
            .tag_stats
            .as_ref()
            .map_or(0, |s| Arc::as_ptr(s) as usize),
    }
}

/// The folded, usage-sorted rows of the whole tag catalog (most used first, then by name),
/// cached until the catalog, the tag revision or the loaded counts change. The one list the
/// Tags tab, the search box, the tag fields and the tag pickers all rank from, so typing never
/// re-folds and re-sorts 12k tags and zero-item tags are in it like any other.
pub fn tag_base_rows(state: &DesktopState) -> Rc<Vec<TagRow>> {
    type BaseSlot = Option<(TagBaseKey, Rc<Vec<TagRow>>)>;
    thread_local! {
        static BASE: RefCell<BaseSlot> = const { RefCell::new(None) };
    }
    let key = tag_base_key(state);
    BASE.with(|c| {
        if let Some((k, rows)) = c.borrow().as_ref()
            && *k == key
        {
            return Rc::clone(rows);
        }
        let built = Rc::new(build_tag_rows(
            &state.tag_catalog,
            state.quick_switcher.tag_stats.as_deref(),
        ));
        *c.borrow_mut() = Some((key, Rc::clone(&built)));
        built
    })
}

/// The cached [`TagList`] for the open query. The sorted base rows (fold + sort of the whole
/// catalog) are cached separately ([`tag_base_rows`]), keyed without the query, so typing only
/// re-filters.
pub fn tag_list(state: &DesktopState) -> Rc<TagList> {
    type ListSlot = Option<(TagBaseKey, String, Rc<TagList>)>;
    thread_local! {
        static LIST: RefCell<ListSlot> = const { RefCell::new(None) };
    }
    let stats = state.quick_switcher.tag_stats.clone();
    let key = tag_base_key(state);
    let query = state.quick_switcher.query.clone();
    if let Some(hit) = LIST.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(k, q, _)| *k == key && *q == query)
            .map(|(_, _, l)| Rc::clone(l))
    }) {
        return hit;
    }
    let rows = tag_base_rows(state);
    let display = filter_tag_rows(&rows, &query);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (key.catalog_len, key.tags_rev, key.stats_ptr, &query).hash(&mut hasher);
    let list = Rc::new(TagList {
        rows,
        display,
        stats,
        version: hasher.finish(),
    });
    LIST.with(|c| *c.borrow_mut() = Some((key, query, Rc::clone(&list))));
    list
}

/// Indices into `state.smart_folders` matching the query.
pub fn smart_folder_matches(state: &DesktopState) -> Vec<usize> {
    let folded_query = fold_unicode(state.quick_switcher.query.trim());
    let terms = query_terms(&folded_query);
    state
        .smart_folders
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            let name = fold_unicode(&p.name);
            terms.iter().all(|t| name.contains(t))
        })
        .map(|(i, _)| i)
        .collect()
}

// ── Tag filter editing ─────────────────────────────────────────────────────────────────────

/// How several included tags combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TagMatchMode {
    /// Items must carry every included tag.
    #[default]
    All,
    /// Items must carry at least one included tag.
    Any,
}

/// One editable chip of the active tag filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagChip {
    Tag {
        id: TagId,
        excluded: bool,
        exact: bool,
    },
    Untagged,
}

/// The active tag filter as chips plus the include match mode, read from `filter.tags`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TagFilterView {
    pub chips: Vec<TagChip>,
    pub mode: TagMatchMode,
}

impl TagFilterView {
    pub fn included(&self) -> usize {
        self.chips
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    TagChip::Tag {
                        excluded: false,
                        ..
                    }
                )
            })
            .count()
    }

    pub fn state_of(&self, tag: TagId) -> Option<bool> {
        self.chips.iter().find_map(|c| match c {
            TagChip::Tag { id, excluded, .. } if *id == tag => Some(*excluded),
            _ => None,
        })
    }
}

/// Reads the chips out of `preds` (the single source of truth, shared with the header bar).
/// A filter containing any `AnyOf` reads as [`TagMatchMode::Any`].
pub fn read_tag_filter(preds: &[TagPredicate]) -> TagFilterView {
    let mut view = TagFilterView::default();
    let mut seen: HashSet<TagId> = HashSet::new();
    let mut push = |view: &mut TagFilterView, id: TagId, excluded: bool, exact: bool| {
        if seen.insert(id) {
            view.chips.push(TagChip::Tag {
                id,
                excluded,
                exact,
            });
        }
    };
    for pred in preds {
        match pred {
            TagPredicate::Has(id) => push(&mut view, *id, false, false),
            TagPredicate::HasExact(id) => push(&mut view, *id, false, true),
            TagPredicate::Not(id) => push(&mut view, *id, true, false),
            TagPredicate::NotExact(id) => push(&mut view, *id, true, true),
            TagPredicate::AllOf(ids) => {
                ids.iter().for_each(|id| push(&mut view, *id, false, false))
            }
            TagPredicate::AnyOf(ids) if !ids.is_empty() => {
                view.mode = TagMatchMode::Any;
                ids.iter().for_each(|id| push(&mut view, *id, false, false));
            }
            TagPredicate::AnyOf(_) => {}
            TagPredicate::Untagged => view.chips.push(TagChip::Untagged),
        }
    }
    view
}

/// The active tag filter as editable chips, with the include match mode taken from the header
/// filter bar's own state (`tag_filter_parts`), so the two surfaces always agree — even for
/// "Any" with a single included tag, which has no `AnyOf` predicate to read it from.
pub fn tag_filter_view(state: &DesktopState) -> TagFilterView {
    let mut view = read_tag_filter(&state.filter.tags);
    view.mode = if state.tag_filter_parts().2 {
        TagMatchMode::Any
    } else {
        TagMatchMode::All
    };
    view
}

impl DesktopState {
    /// Toggles `tag` in the active tag filter: it leaves the filter when it is part of it
    /// (included or excluded), and is included otherwise. Edits go through the header filter
    /// bar's `tag_filter_*` methods, so both surfaces share one set of rules.
    pub fn switcher_toggle_tag(&mut self, tag: TagId) {
        match self.tag_filter_mark(tag) {
            Some(crate::filter_ui::TagMark::Include) => self.tag_filter_toggle_include(tag),
            Some(crate::filter_ui::TagMark::Exclude) => self.tag_filter_toggle_exclude(tag),
            None => self.tag_filter_toggle_include(tag),
        }
        if self.tag_filter_mark(tag).is_none() {
            self.clear_matching_toast_filter(ToastFilterLink::Tag(tag));
        }
    }

    /// Flips a tag in the filter between included and excluded; a tag not in the filter is
    /// left alone.
    pub fn switcher_flip_tag(&mut self, tag: TagId) {
        match self.tag_filter_mark(tag) {
            Some(crate::filter_ui::TagMark::Include) => self.tag_filter_toggle_exclude(tag),
            Some(crate::filter_ui::TagMark::Exclude) => self.tag_filter_toggle_include(tag),
            None => {}
        }
    }

    /// Excludes `tag`: flips it when it is already part of the filter.
    pub fn switcher_exclude_tag(&mut self, tag: TagId) {
        if self.tag_filter_mark(tag) != Some(crate::filter_ui::TagMark::Exclude) {
            self.tag_filter_toggle_exclude(tag);
        }
    }

    pub fn switcher_remove_tag(&mut self, tag: TagId) {
        match self.tag_filter_mark(tag) {
            Some(crate::filter_ui::TagMark::Include) => self.tag_filter_toggle_include(tag),
            Some(crate::filter_ui::TagMark::Exclude) => self.tag_filter_toggle_exclude(tag),
            None => {}
        }
        self.clear_matching_toast_filter(ToastFilterLink::Tag(tag));
    }

    pub fn switcher_remove_untagged(&mut self) {
        self.filter
            .tags
            .retain(|p| !matches!(p, TagPredicate::Untagged));
        self.apply_filter_change();
    }

    pub fn switcher_set_match_mode(&mut self, mode: TagMatchMode) {
        self.tag_filter_set_any(mode == TagMatchMode::Any);
    }

    pub fn switcher_clear_tag_filter(&mut self) {
        self.tag_filter_clear();
    }
}

// ── Actions & keys ─────────────────────────────────────────────────────────────────────────

fn row_key(state: &DesktopState, position: usize) -> Option<String> {
    match state.quick_switcher.tab {
        SwitcherTab::Folders => {
            let list = folder_list(state);
            let d = list.display.get(position)?;
            Some(format!(
                "qs-folder-{}",
                list.index.rows[d.idx as usize].folder_id.0
            ))
        }
        SwitcherTab::Tags => {
            let list = tag_list(state);
            let i = *list.display.get(position)?;
            Some(format!("qs-tag-{}", list.rows[i as usize].id.0))
        }
        SwitcherTab::SmartFolders => {
            let i = *smart_folder_matches(state).get(position)?;
            Some(format!("qs-smart-{i}"))
        }
    }
}

/// Scrolls the list so the highlighted row is visible (the three tabs share one viewport, so
/// its old offset must never survive a new list).
fn reveal_selection(state: &DesktopState, tx: &mut Tx) {
    let selected = state.quick_switcher.selected;
    match (selected, row_key(state, selected)) {
        (0, _) | (_, None) => tx.scroll_to_y(LIST_KEY, 0.0),
        (_, Some(key)) => tx.scroll_into_view_in(LIST_KEY, key),
    }
}

fn set_tab(state: &mut DesktopState, tab: SwitcherTab, tx: &mut Tx) {
    state.quick_switcher.tab = tab;
    if tab == SwitcherTab::Tags {
        state.ensure_tag_stats();
    }
    state.reset_switcher_selection();
    reveal_selection(state, tx);
}

fn move_selection(state: &mut DesktopState, delta: isize, wrap: bool, tx: &mut Tx) {
    let len = state.switcher_len();
    if len == 0 {
        return;
    }
    let cur = state.quick_switcher.selected.min(len - 1) as isize;
    let mut next = cur + delta;
    next = if wrap {
        next.rem_euclid(len as isize)
    } else {
        next.clamp(0, len as isize - 1)
    };
    state.quick_switcher.selected = next as usize;
    if let Some(key) = row_key(state, next as usize) {
        tx.scroll_into_view_in(LIST_KEY, key);
    }
}

/// Opens `folder` through the sidebar's own path (smart flags cleared, ancestors revealed).
/// Closes the lightbox Viewer before the list under it changes: it would otherwise keep
/// showing an item that is not in the new folder's list (and Prev / Next would walk the wrong
/// list).
fn leave_viewer(state: &mut DesktopState) {
    if !state.viewer_open {
        return;
    }
    // The viewer's own close: it also ends a crop session, saves the loupe preference and
    // clears the loupe's hover state.
    state.close_viewer();
    state.viewer_chrome_hidden = false;
    state.viewer_slideshow = false;
    state.viewer_compare_item = None;
    if !state.any_viewer_open() {
        crate::viewer::stop_video_player();
    }
}

/// Navigating from the switcher closed a fullscreen Viewer: leave OS fullscreen with it. Every
/// route (keyboard, mouse) calls this with the fullscreen flag read before it navigated.
fn exit_fullscreen_with_viewer(state: &mut DesktopState, was_fullscreen: bool, tx: &mut Tx) {
    if was_fullscreen && !state.viewer_open && state.viewer_fullscreen {
        state.viewer_fullscreen = false;
        crate::window_pin::set_full_screen(tx, false);
    }
}

pub fn open_folder(state: &mut DesktopState, folder: FolderId) {
    state.close_quick_switcher();
    leave_viewer(state);
    crate::sidebar::reveal_folder(state, folder);
    crate::sidebar::open_folder(state, folder);
}

fn open_smart_folder(state: &mut DesktopState, index: usize) {
    state.close_quick_switcher();
    leave_viewer(state);
    if let Some(id) = state.smart_folders.get(index).map(|p| p.id.clone()) {
        state.apply_smart_folder(&id);
    }
}

/// Runs the highlighted row: opens a folder / Smart Folder (closing the switcher) or toggles a
/// tag (staying open so several tags can be picked).
fn activate(state: &mut DesktopState, position: usize, tx: &mut Tx) {
    match state.quick_switcher.tab {
        SwitcherTab::Folders => {
            let list = folder_list(state);
            if let Some(d) = list.display.get(position) {
                open_folder(state, list.index.rows[d.idx as usize].folder_id);
            }
        }
        SwitcherTab::Tags => {
            let list = tag_list(state);
            if let Some(&i) = list.display.get(position) {
                state.switcher_toggle_tag(list.rows[i as usize].id);
                tx.focus_when_shown(INPUT_KEY, false);
            }
        }
        SwitcherTab::SmartFolders => {
            if let Some(&i) = smart_folder_matches(state).get(position) {
                open_smart_folder(state, i);
            }
        }
    }
}

/// Navigation keys of the switcher. Returns `true` when the key was consumed.
pub fn switcher_key(state: &mut DesktopState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if state.matches_shortcut(crate::state::ShortcutAction::QuickSwitcher, ev) {
        state.close_quick_switcher();
        return true;
    }
    let primary = ev.mods.cmd || ev.mods.ctrl;
    if primary || ev.mods.alt {
        return false;
    }
    match &ev.key {
        Key::Escape => {
            state.close_quick_switcher();
            true
        }
        Key::Tab => {
            let tab = if ev.mods.shift {
                state.quick_switcher.tab.prev()
            } else {
                state.quick_switcher.tab.next()
            };
            set_tab(state, tab, tx);
            true
        }
        Key::Down => {
            move_selection(state, 1, true, tx);
            true
        }
        Key::Up => {
            move_selection(state, -1, true, tx);
            true
        }
        Key::PageDown => {
            move_selection(state, PAGE_ROWS as isize, false, tx);
            true
        }
        Key::PageUp => {
            move_selection(state, -(PAGE_ROWS as isize), false, tx);
            true
        }
        Key::Enter if ev.mods.shift && state.quick_switcher.tab == SwitcherTab::Tags => {
            // Shift+Enter excludes the highlighted tag (or flips it when it is already in the
            // filter): the keyboard path to the chips' include / exclude switch.
            let list = tag_list(state);
            if let Some(&i) = list.display.get(state.quick_switcher.selected) {
                let tag = list.rows[i as usize].id;
                match tag_filter_view(state).state_of(tag) {
                    Some(_) => state.switcher_flip_tag(tag),
                    None => state.switcher_exclude_tag(tag),
                }
            }
            true
        }
        Key::Enter => {
            let position = state.quick_switcher.selected;
            activate(state, position, tx);
            true
        }
        _ => false,
    }
}

/// Window-level key guard while the switcher is open: nothing may reach the grid shortcuts
/// (`Delete`, `0`–`5`, `T`, …). Keys the field handles itself fall through as `false`.
pub fn global_key(state: &mut DesktopState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let was_fullscreen = state.viewer_fullscreen;
    let handled = global_key_inner(state, ev, tx);
    exit_fullscreen_with_viewer(state, was_fullscreen, tx);
    handled
}

fn global_key_inner(state: &mut DesktopState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // The palette and the switcher never stack: Ctrl+K hands over to the palette.
    if state.matches_shortcut(crate::state::ShortcutAction::CommandPalette, ev) {
        state.close_quick_switcher();
        state.command_palette_open = true;
        return true;
    }
    if switcher_key(state, ev, tx) {
        return true;
    }
    if tx.focused() == Some(INPUT_KEY) {
        return false;
    }
    // Focus drifted off the field (a pressed row, the chips): take it back and swallow the key
    // so it cannot fire a grid shortcut.
    tx.focus_when_shown(INPUT_KEY, false);
    true
}

fn on_query_changed(state: &mut DesktopState, tx: &mut Tx) {
    state
        .quick_switcher
        .query
        .clone_from(&state.quick_switcher.edit.text);
    state.reset_switcher_selection();
    reveal_selection(state, tx);
}

// ── View ───────────────────────────────────────────────────────────────────────────────────

/// The Quick Switcher overlay.
pub fn quick_switcher_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    let (window_w, window_h) = cx.window_size();
    let width = (window_w - 2.0 * WINDOW_MARGIN).clamp(PANEL_MIN_WIDTH, PANEL_WIDTH);
    // Top-anchored: the panel never re-centres (and moves rows under the pointer) when its
    // height changes with the tab or the tag-filter strip.
    let top = (window_h * 0.14).clamp(WINDOW_MARGIN, 140.0);
    col()
        .key("quick-switcher")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .items_center()
        .pt(top)
        .fill(scrim(theme))
        .backdrop_blur(MODAL_BACKDROP_BLUR)
        .raise()
        .child(panel(state, theme, width))
}

fn panel(state: &DesktopState, theme: &PhoenixTheme, width: f32) -> El {
    let tab = state.quick_switcher.tab;
    let mut body = col()
        .key("quick-switcher-panel")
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
        .modal(true, |s: &mut DesktopState| s.close_quick_switcher())
        .on_escape(|s: &mut DesktopState, _tx| s.close_quick_switcher())
        .child(search_field(state, theme))
        .child(tab_strip(state, theme));
    if tab == SwitcherTab::Tags
        && let Some(chips) = tag_filter_chips(state, theme)
    {
        body = body.child(chips);
    }
    body.child(list_view(state, theme))
        .child(footer(state, theme))
}

fn search_field(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let label = match state.quick_switcher.tab {
        SwitcherTab::Folders => "Search folders",
        SwitcherTab::Tags => "Search tags",
        SwitcherTab::SmartFolders => "Search Smart Folders",
    };
    row()
        .key("quick-switcher-search")
        .fill(theme.card)
        .w_full()
        .h(44.0)
        .px(14.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .child(icon(&assets::SEARCH, ui::ICON_TOOL).color(theme.accent))
        .child(
            text_input(&state.quick_switcher.edit, ui::TYPE_SEARCH)
                .key(INPUT_KEY)
                .single_line()
                .max_len(MAX_QUERY_LEN)
                .h(28.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(rune::Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .autofocus()
                .label(label)
                .placeholder(placeholder_text(label), theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(|s: &mut DesktopState| &mut s.quick_switcher.edit)
                .on_input_change(|s: &mut DesktopState, tx| on_query_changed(s, tx))
                .on_input_key(switcher_key),
        )
}

/// The empty-field hint. The insertion caret blinks at the very start of the field, exactly where
/// a placeholder is drawn, so the hint starts a few points to its right (two thin spaces)
/// instead of the caret sitting on its first letter.
fn placeholder_text(label: &str) -> String {
    format!("{PLACEHOLDER_INSET}{label}…")
}

/// Two thin spaces: roughly the caret's width plus a hair of air at the switcher's text size.
const PLACEHOLDER_INSET: &str = "\u{2009}\u{2009}";

fn tab_strip(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let active = state.quick_switcher.tab;
    row()
        .key("quick-switcher-tabs")
        .w_full()
        .h(38.0)
        .px(12.0)
        .gap(2.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .role("tablist")
        .children(SwitcherTab::ALL.iter().map(|&tab| {
            let is_active = tab == active;
            el().key(format!("quick-switcher-tab-{}", tab.slug()))
                .h(26.0)
                .px(10.0)
                .radius(ui::RADIUS_SMALL)
                .center()
                .role("tab")
                .label(tab.label())
                .focusable(false)
                .checked(is_active)
                .fill(if is_active {
                    theme.selrow
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if is_active { theme.selrow } else { theme.hover })
                .on_press_tx(move |s: &mut DesktopState, tx: &mut Tx| {
                    set_tab(s, tab, tx);
                    tx.focus_when_shown(INPUT_KEY, false);
                })
                .child(
                    text(tab.label())
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(if is_active {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        }),
                )
        }))
}

fn list_view(state: &DesktopState, theme: &PhoenixTheme) -> El {
    // The list is top-anchored. Only its bottom edge moves when filtering.
    let selected = state.quick_switcher.selected;
    let theme_copy = *theme;
    let shell = |count: usize, inner: El| {
        let height = count.clamp(3, VISIBLE_ROWS) as f32 * ROW_HEIGHT + 12.0;
        col()
            .key("quick-switcher-list-wrap")
            .w_full()
            .h(height)
            .child(inner)
    };
    match state.quick_switcher.tab {
        SwitcherTab::Folders => {
            let list = folder_list(state);
            if list.display.is_empty() {
                return shell(0, empty_state("No matching folders", theme));
            }
            let (key_list, build_list, version) = (list.clone(), list.clone(), list.version);
            shell(
                list.display.len(),
                col()
                    .key(LIST_KEY)
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .padding(6.0)
                    .scroll(ScrollSpec::default())
                    .child(
                        col()
                            .key("quick-switcher-rows")
                            .w_full()
                            .growth(rune::GrowthSpec::default())
                            .virtual_rows(
                                list.display.len(),
                                ROW_HEIGHT,
                                move |_: &DesktopState, i| {
                                    let d = key_list.display[i];
                                    format!(
                                        "qs-folder-{}",
                                        key_list.index.rows[d.idx as usize].folder_id.0
                                    )
                                    .into()
                                },
                                move |s: &DesktopState, i| {
                                    folder_row(
                                        &build_list,
                                        i,
                                        i == s.quick_switcher.selected,
                                        &theme_copy,
                                    )
                                },
                            )
                            .virtual_rows_version(version),
                    ),
            )
        }
        SwitcherTab::Tags => {
            let list = tag_list(state);
            if list.rows.is_empty() {
                return shell(0, empty_state("No tags yet", theme));
            }
            if list.display.is_empty() {
                return shell(0, empty_state("No matching tags", theme));
            }
            let (key_list, build_list, version) = (list.clone(), list.clone(), list.version);
            shell(
                list.display.len(),
                col()
                    .key(LIST_KEY)
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .padding(6.0)
                    .scroll(ScrollSpec::default())
                    .child(
                        col()
                            .key("quick-switcher-rows")
                            .w_full()
                            .growth(rune::GrowthSpec::default())
                            .virtual_rows(
                                list.display.len(),
                                ROW_HEIGHT,
                                move |_: &DesktopState, i| {
                                    format!(
                                        "qs-tag-{}",
                                        key_list.rows[key_list.display[i] as usize].id.0
                                    )
                                    .into()
                                },
                                move |s: &DesktopState, i| {
                                    tag_row(
                                        s,
                                        &build_list,
                                        i,
                                        i == s.quick_switcher.selected,
                                        &theme_copy,
                                    )
                                },
                            )
                            .virtual_rows_version(version),
                    ),
            )
        }
        SwitcherTab::SmartFolders => {
            let matches = smart_folder_matches(state);
            if matches.is_empty() {
                let message = if state.smart_folders.is_empty() {
                    "No Smart Folders yet"
                } else {
                    "No matching Smart Folders"
                };
                return shell(0, empty_state(message, theme));
            }
            shell(
                matches.len(),
                col()
                    .key(LIST_KEY)
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .padding(6.0)
                    .scroll(ScrollSpec::default())
                    .children(matches.iter().enumerate().map(|(position, &index)| {
                        smart_row(state, index, position, position == selected, theme)
                    })),
            )
        }
    }
}

fn empty_state(message: &str, theme: &PhoenixTheme) -> El {
    col()
        .key("quick-switcher-empty")
        .w_full()
        .grow(1.0)
        .center()
        .child(
            text(message.to_string())
                .font(TYPE_META_MEDIUM)
                .color(theme.text_secondary),
        )
}

/// Shared row chrome: height, selection fill, hover.
fn row_shell(key: String, active: bool, theme: &PhoenixTheme) -> El {
    row()
        .key(key)
        .w_full()
        .h(ROW_HEIGHT)
        .px(8.0)
        .gap(ui::GAP_ROW)
        .radius(ui::RADIUS_SMALL)
        .center_y()
        .role("option")
        .checked(active)
        .fill(if active {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if active { theme.selrow } else { theme.hover })
}

fn folder_row(list: &FolderList, position: usize, active: bool, theme: &PhoenixTheme) -> El {
    let d = list.display[position];
    let r = &list.index.rows[d.idx as usize];
    let parent = list.index.parent[d.idx as usize];
    let parent_name = (parent != NO_PARENT).then(|| list.index.rows[parent as usize].name.clone());
    let id = r.folder_id;
    let indent = r.depth.min(MAX_INDENT_LEVELS) as f32 * FOLDER_INDENT;
    let label = match &parent_name {
        Some(p) => format!("{}, in {p}", r.name),
        None => r.name.clone(),
    };
    let mut el_row = row_shell(format!("qs-folder-{}", id.0), active, theme)
        .pl(8.0 + indent)
        .label(label)
        .on_press_tx(move |s: &mut DesktopState, tx: &mut Tx| {
            let was_fullscreen = s.viewer_fullscreen;
            open_folder(s, id);
            exit_fullscreen_with_viewer(s, was_fullscreen, tx);
        })
        .child(icon(&assets::FOLDER_SIMPLE, 15.0).color(if d.is_match {
            theme.text_secondary
        } else {
            theme.text_tertiary
        }))
        .child(
            text(r.name.clone())
                .font(TYPE_BODY_MEDIUM)
                .color(if d.is_match {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                })
                .min_w(0.0)
                .truncate(),
        )
        .child(el().grow(1.0));
    if let Some(parent_name) = parent_name {
        el_row = el_row.child(
            text(parent_name)
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .max_w(190.0)
                .truncate(),
        );
    }
    el_row
}

fn tag_dot_color(row: &TagRow, stats: Option<&TagStats>, theme: &PhoenixTheme) -> Color {
    let custom = stats
        .and_then(|s| s.group_colors.get(&row.group))
        .map(String::as_str);
    tag_pill_palette(&row.name, &row.group, custom, theme.dark).dot
}

fn tag_row(
    state: &DesktopState,
    list: &TagList,
    position: usize,
    active: bool,
    theme: &PhoenixTheme,
) -> El {
    let r = &list.rows[list.display[position] as usize];
    let id = r.id;
    let filter_state = tag_filter_view(state).state_of(id);
    let a11y = match filter_state {
        Some(false) => format!("{}, in the filter. Click to remove", r.name),
        Some(true) => format!("{}, excluded. Click to remove", r.name),
        None => format!("Filter by {}", r.name),
    };
    let mut el_row = row_shell(format!("qs-tag-{}", id.0), active, theme)
        .label(a11y)
        .on_press_tx(move |s: &mut DesktopState, tx: &mut Tx| {
            s.switcher_toggle_tag(id);
            tx.focus_when_shown(INPUT_KEY, false);
        })
        .child(
            el().key(format!("qs-tag-dot-{}", id.0))
                .size(8.0, 8.0)
                .radius(4.0)
                .fill(tag_dot_color(r, list.stats.as_deref(), theme)),
        )
        .child(
            text(r.name.clone())
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary)
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(r.group.clone())
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .min_w(0.0)
                .truncate(),
        )
        .child(el().grow(1.0));
    if let Some(count) = r.count {
        el_row = el_row.child(
            text(crate::sidebar::format_count(count))
                .key(format!("qs-tag-count-{}", id.0))
                .font(TYPE_MICRO_TABULAR)
                .color(theme.text_tertiary),
        );
    }
    match filter_state {
        Some(false) => el_row.child(icon(&assets::CHECK, 13.0).color(theme.accent)),
        Some(true) => el_row.child(icon(&assets::MINUS, 13.0).color(theme.destructive)),
        None => el_row.child(el().size(13.0, 13.0)),
    }
}

fn smart_row(
    state: &DesktopState,
    index: usize,
    _position: usize,
    active: bool,
    theme: &PhoenixTheme,
) -> El {
    let preset = &state.smart_folders[index];
    let applied = state.active_smart_folder.as_deref() == Some(preset.id.as_str());
    let mut r = row_shell(format!("qs-smart-{index}"), active, theme)
        .label(preset.name.clone())
        .on_press_tx(move |s: &mut DesktopState, tx: &mut Tx| {
            let was_fullscreen = s.viewer_fullscreen;
            open_smart_folder(s, index);
            exit_fullscreen_with_viewer(s, was_fullscreen, tx);
        })
        .child(icon(&assets::SMART_FOLDER, 15.0).color(theme.text_secondary))
        .child(
            text(preset.name.clone())
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary)
                .min_w(0.0)
                .truncate(),
        )
        .child(el().grow(1.0));
    if applied {
        r = r.child(icon(&assets::CHECK, 13.0).color(theme.accent));
    }
    r
}

// ── Active tag filter chips ────────────────────────────────────────────────────────────────

fn tag_filter_chips(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    let view = tag_filter_view(state);
    if view.chips.is_empty() {
        // A fixed-height placeholder: the list below never jumps when the first chip appears.
        return Some(
            row()
                .key("quick-switcher-filter")
                .w_full()
                .h(CHIP_STRIP_HEIGHT)
                .px(12.0)
                .center_y()
                .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
                .fill(theme.sidebar)
                .child(
                    text("No tag filter — click a tag to add it")
                        .key("quick-switcher-filter-empty")
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                ),
        );
    }
    let stats = state.quick_switcher.tag_stats.as_deref();
    let mut wrap = row()
        .key("quick-switcher-chips")
        .flex_wrap()
        .gap(5.0)
        .grow(1.0);
    for chip in &view.chips {
        wrap = wrap.child(match chip {
            TagChip::Tag {
                id,
                excluded,
                exact,
            } => tag_chip(state, *id, *excluded, *exact, stats, theme),
            TagChip::Untagged => untagged_chip(theme),
        });
    }
    let mode_control = (view.included() >= 1).then(|| mode_toggle(view.mode, theme));
    let mut line = row()
        .key("quick-switcher-filter")
        .w_full()
        .min_h(CHIP_STRIP_HEIGHT)
        .px(12.0)
        .py(8.0)
        .gap(ui::GAP_ROW)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .fill(theme.sidebar)
        .child(
            col()
                .key("quick-switcher-chips-scroll")
                .grow(1.0)
                .min_w(0.0)
                .max_h(74.0)
                .scroll(ScrollSpec::default())
                .child(wrap),
        );
    if let Some(mode) = mode_control {
        line = line.child(mode);
    }
    Some(
        line.child(
            el().key("quick-switcher-clear-tags")
                .h(22.0)
                .px(8.0)
                .radius(5.0)
                .center()
                .role("button")
                .label("Clear tag filter")
                .focusable(false)
                .hover_fill(theme.hover)
                .on_press_tx(|s: &mut DesktopState, tx: &mut Tx| {
                    s.switcher_clear_tag_filter();
                    tx.focus_when_shown(INPUT_KEY, false);
                })
                .child(
                    text("Clear")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                ),
        ),
    )
}

fn tag_chip(
    state: &DesktopState,
    id: TagId,
    excluded: bool,
    exact: bool,
    stats: Option<&TagStats>,
    theme: &PhoenixTheme,
) -> El {
    let (name, group) = state
        .tag_catalog
        .get(&id)
        .map(|i| (i.name.clone(), i.group.clone()))
        .unwrap_or_else(|| (format!("tag {}", id.0), String::new()));
    let custom = stats
        .and_then(|s| s.group_colors.get(&group))
        .map(String::as_str);
    let pal = if excluded {
        tag_pill_palette("rating:nsfw", "rating", None, theme.dark)
    } else {
        tag_pill_palette(&name, &group, custom, theme.dark)
    };
    let flip_label = if excluded {
        format!("Include {name}")
    } else {
        format!("Exclude {name}")
    };
    let display_label = match (excluded, exact) {
        (true, true) => format!("−={name}"),
        (true, false) => format!("−{name}"),
        (false, true) => format!("={name}"),
        (false, false) => name.clone(),
    };
    row()
        .key(format!("qs-chip-{}", id.0))
        .h(24.0)
        .pl(8.0)
        .pr(2.0)
        .gap(2.0)
        .radius(ui::RADIUS_SMALL)
        .center_y()
        .border(1.0, pal.border)
        .fill(pal.fill)
        .role("group")
        .label(format!(
            "{} {name}",
            match (excluded, exact) {
                (true, true) => "Excluded exact tag",
                (true, false) => "Excluded tag",
                (false, true) => "Included exact tag",
                (false, false) => "Included tag",
            }
        ))
        .child(
            text(display_label)
                .key(format!("qs-chip-label-{}", id.0))
                .font(TYPE_META_MEDIUM)
                .color(pal.ink)
                .min_w(0.0)
                .truncate(),
        )
        .child(chip_button(
            format!("qs-chip-flip-{}", id.0),
            flip_label,
            if excluded {
                &assets::PLUS
            } else {
                &assets::MINUS
            },
            pal.ink,
            move |s: &mut DesktopState| s.switcher_flip_tag(id),
            theme,
        ))
        .child(chip_button(
            format!("qs-chip-remove-{}", id.0),
            format!("Remove {name} from the tag filter"),
            &assets::X_MARK,
            pal.ink,
            move |s: &mut DesktopState| s.switcher_remove_tag(id),
            theme,
        ))
}

fn untagged_chip(theme: &PhoenixTheme) -> El {
    row()
        .key("qs-chip-untagged")
        .h(24.0)
        .pl(8.0)
        .pr(2.0)
        .gap(2.0)
        .radius(ui::RADIUS_SMALL)
        .center_y()
        .border(1.0, theme.border_strong)
        .fill(theme.ctl)
        .child(
            text("Untagged")
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary),
        )
        .child(chip_button(
            "qs-chip-remove-untagged".to_string(),
            "Remove Untagged from the tag filter".to_string(),
            &assets::X_MARK,
            theme.text_secondary,
            |s: &mut DesktopState| s.switcher_remove_untagged(),
            theme,
        ))
}

fn chip_button(
    key: String,
    label: String,
    glyph: &'static rune::Icon,
    color: Color,
    on_press: impl Fn(&mut DesktopState) + 'static,
    theme: &PhoenixTheme,
) -> El {
    el().key(key)
        .size(20.0, 20.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(label.clone())
        .focusable(false)
        .hover_fill(theme.hover)
        .help(label.clone())
        .on_press_tx(move |s: &mut DesktopState, tx: &mut Tx| {
            on_press(s);
            tx.focus_when_shown(INPUT_KEY, false);
        })
        .child(icon(glyph, 11.0).color(color))
}

/// `Any | All` segmented control for the included tags.
fn mode_toggle(mode: TagMatchMode, theme: &PhoenixTheme) -> El {
    let segment =
        |key: &'static str, label: &'static str, this: TagMatchMode, help: &'static str| {
            let on = mode == this;
            el().key(key)
                .h(22.0)
                .px(9.0)
                .radius(5.0)
                .center()
                .role("button")
                .label(help)
                .checked(on)
                .focusable(false)
                .fill(if on {
                    theme.ctl_strong
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if on { theme.ctl_strong } else { theme.hover })
                .on_press_tx(move |s: &mut DesktopState, tx: &mut Tx| {
                    s.switcher_set_match_mode(this);
                    tx.focus_when_shown(INPUT_KEY, false);
                })
                .child(text(label).font(TYPE_MICRO_CONTROL).color(if on {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }))
        };
    row()
        .key("quick-switcher-mode")
        .gap(1.0)
        .padding(1.0)
        .radius(ui::RADIUS_SMALL)
        .fill(theme.ctl)
        .role("group")
        .label("Tag match mode")
        .child(segment(
            "qs-mode-any",
            "Any",
            TagMatchMode::Any,
            "Match items with any included tag",
        ))
        .child(segment(
            "qs-mode-all",
            "All",
            TagMatchMode::All,
            "Match items with all included tags",
        ))
}

// ── Footer ─────────────────────────────────────────────────────────────────────────────────

fn footer(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let hint = |label, keys| crate::command_palette::key_hint(label, keys, theme);
    row()
        .key("quick-switcher-footer")
        .w_full()
        .h(30.0)
        .px(12.0)
        .gap(16.0)
        .center_y()
        .fill(theme.sidebar)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(hint("Switch tab", "Tab"))
        .child(hint("Move", "↑↓"))
        .child(hint("Select", "↵"))
        .children((state.quick_switcher.tab == SwitcherTab::Tags).then(|| hint("Exclude", "⇧↵")))
        .child(hint("Close", "Esc"))
}

// ── Headless snapshot scenes ───────────────────────────────────────────────────────────────

fn scene_base(dark: bool, tab: SwitcherTab, query: &str) -> DesktopState {
    let mut state = crate::demo_state(dark, crate::state::ActiveView::SetDetail);
    state.open_quick_switcher(tab);
    state.quick_switcher.query = query.to_string();
    state.quick_switcher.edit = TextEdit::new(query);
    state.reset_switcher_selection();
    state
}

pub fn scene_folders(state: &mut DesktopState) {
    *state = scene_base(true, SwitcherTab::Folders, "");
}

pub fn scene_folders_filtered(state: &mut DesktopState) {
    *state = scene_base(true, SwitcherTab::Folders, "tra");
}

fn seed_demo_tag_stats(state: &mut DesktopState) {
    let counts = [
        (1, 412),
        (2, 188),
        (3, 640),
        (4, 233),
        (5, 97),
        (6, 76),
        (7, 1204),
        (11, 52),
        (12, 31),
    ];
    state.quick_switcher.tag_stats = Some(Arc::new(TagStats {
        counts: counts.iter().map(|&(id, n)| (TagId(id), n)).collect(),
        group_colors: HashMap::new(),
        rev: state.tags_browser_rev,
        ..TagStats::default()
    }));
}

fn tags_scene(dark: bool) -> DesktopState {
    let mut state = scene_base(dark, SwitcherTab::Tags, "");
    seed_demo_tag_stats(&mut state);
    state.filter.tags = vec![
        TagPredicate::AnyOf(vec![TagId(7), TagId(1)]),
        TagPredicate::Not(TagId(3)),
    ];
    state
}

pub fn scene_tags(state: &mut DesktopState) {
    *state = tags_scene(true);
}

pub fn scene_tags_light(state: &mut DesktopState) {
    *state = tags_scene(false);
}

pub fn scene_smart_folders(state: &mut DesktopState) {
    *state = scene_base(true, SwitcherTab::SmartFolders, "");
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::TagId;

    fn folder(id: u32, parent: Option<u32>, name: &str) -> Folder {
        Folder {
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
            item_count: 1,
            eagle_extra_json: None,
        }
    }

    fn t(id: u32) -> TagId {
        TagId(id)
    }

    fn sample_tree() -> Vec<Folder> {
        vec![
            folder(1, None, "Cosplay"),
            folder(2, Some(1), "Mira Tanaka"),
            folder(3, Some(2), "Maid Cat"),
            folder(4, Some(2), "Beach Day"),
            folder(5, None, "Landscapes"),
            folder(6, Some(5), "Kyoto"),
            folder(7, None, "京都"),
        ]
    }

    fn names(list: &FolderList) -> Vec<(&str, bool)> {
        list.display
            .iter()
            .map(|d| (list.index.rows[d.idx as usize].name.as_str(), d.is_match))
            .collect()
    }

    // ── Folder index ──

    #[test]
    fn the_placeholder_starts_clear_of_the_caret() {
        let hint = placeholder_text("Search folders");
        assert!(hint.ends_with("Search folders…"));
        let inset = hint.trim_end_matches("Search folders…");
        assert_eq!(inset, PLACEHOLDER_INSET, "the hint is inset from the caret");
        // The inset is real horizontal room (thin spaces measure a few points), not nothing.
        let measured = rune::text::measure(inset, &[], crate::theme::TYPE_BODY, None).0;
        assert!(measured >= 3.0, "{measured} pt of room for the caret");
    }

    #[test]
    fn the_index_flattens_the_whole_tree_with_parent_links() {
        let index = build_folder_index(&sample_tree());
        let rows: Vec<(&str, u32)> = index
            .rows
            .iter()
            .map(|r| (r.name.as_str(), r.depth))
            .collect();
        assert_eq!(
            rows,
            [
                ("Cosplay", 0),
                ("Mira Tanaka", 1),
                ("Beach Day", 2),
                ("Maid Cat", 2),
                ("Landscapes", 0),
                ("Kyoto", 1),
                ("京都", 0),
            ]
        );
        let parent_names: Vec<Option<&str>> = index
            .parent
            .iter()
            .map(|&p| (p != NO_PARENT).then(|| index.rows[p as usize].name.as_str()))
            .collect();
        assert_eq!(
            parent_names,
            [
                None,
                Some("Cosplay"),
                Some("Mira Tanaka"),
                Some("Mira Tanaka"),
                None,
                Some("Landscapes"),
                None
            ]
        );
    }

    #[test]
    fn a_query_keeps_matches_and_their_ancestors_as_context() {
        let index = Rc::new(build_folder_index(&sample_tree()));
        let list = filter_folders(&index, "maid", 0);
        assert_eq!(
            names(&list),
            [
                ("Cosplay", false),
                ("Mira Tanaka", false),
                ("Maid Cat", true)
            ]
        );
        assert_eq!(
            list.first_match, 2,
            "the highlight lands on the match, not its ancestor"
        );
        // Several terms must all match; case and spacing are ignored.
        assert_eq!(
            names(&filter_folders(&index, "  BEACH  day", 0)).last(),
            Some(&("Beach Day", true))
        );
        assert!(filter_folders(&index, "zzz", 0).display.is_empty());
        // Empty query: everything, all real matches.
        let all = filter_folders(&index, "  ", 0);
        assert_eq!(all.display.len(), 7);
        assert!(all.display.iter().all(|d| d.is_match));
    }

    #[test]
    fn japanese_names_match_through_unicode_folding() {
        let index = Rc::new(build_folder_index(&sample_tree()));
        assert_eq!(names(&filter_folders(&index, "京", 0)), [("京都", true)]);
        // Full-width Latin and katakana fold onto the plain forms.
        let tree = vec![folder(1, None, "ミラ"), folder(2, None, "Ａｂｃ")];
        let index = Rc::new(build_folder_index(&tree));
        assert_eq!(names(&filter_folders(&index, "みら", 0)), [("ミラ", true)]);
        assert_eq!(names(&filter_folders(&index, "abc", 0)), [("Ａｂｃ", true)]);
    }

    #[test]
    fn the_version_changes_with_the_query_but_not_with_the_selection() {
        let index = Rc::new(build_folder_index(&sample_tree()));
        let a = filter_folders(&index, "ma", 7).version;
        assert_eq!(a, filter_folders(&index, "ma", 7).version);
        assert_ne!(a, filter_folders(&index, "mai", 7).version);
        assert_ne!(a, filter_folders(&index, "ma", 8).version);
    }

    /// A 54k-folder forest: 180 creators × 300 sets.
    fn big_forest() -> Vec<Folder> {
        let mut out = Vec::with_capacity(54_200);
        for c in 0..180u32 {
            out.push(folder(c + 1, None, &format!("Creator {c}")));
            for s in 0..300u32 {
                out.push(folder(
                    1_000 + c * 300 + s,
                    Some(c + 1),
                    &format!("Set {c}-{s}"),
                ));
            }
        }
        out
    }

    #[test]
    fn a_54k_folder_library_indexes_and_filters_quickly() {
        let folders = big_forest();
        assert!(folders.len() > 54_000);
        // Calibrated guard (see `perf_guard`): the index build and the filter are each timed next
        // to the plain linear pass they are built from (fold every name once), so machine load
        // slows both sides and only an algorithmic regression (quadratic parent search, a scan
        // per keystroke over the whole tree) trips it.
        let fold_all = || {
            let n: usize = folders.iter().map(|f| fold_unicode(&f.name).len()).sum();
            crate::perf_guard::keep(n);
        };
        let mut index = None;
        crate::perf_guard::assert_fast(
            "index build",
            std::time::Duration::from_millis(3_000),
            150.0,
            4,
            fold_all,
            || index = Some(Rc::new(build_folder_index(&folders))),
        );
        let index = index.expect("built");
        assert_eq!(index.rows.len(), folders.len());
        let mut list = None;
        crate::perf_guard::assert_fast(
            "filter",
            std::time::Duration::from_millis(500),
            150.0,
            4,
            fold_all,
            || list = Some(filter_folders(&index, "set 17-29", 0)),
        );
        let list = list.expect("filtered");
        // Terms are independent substrings: "set" + "17-29" hits Set 17-29(0..9) and Set 117-29(0..9)
        // (11 each) plus both creators as context rows.
        assert_eq!(list.display.len(), 2 * 11 + 2);
        assert!(list.display[list.first_match].is_match);
    }

    #[test]
    fn a_deep_chain_does_not_overflow_or_loop() {
        let mut tree = vec![folder(1, None, "root")];
        for i in 2..=20_000u32 {
            tree.push(folder(i, Some(i - 1), &format!("level {i}")));
        }
        let index = Rc::new(build_folder_index(&tree));
        let list = filter_folders(&index, "level 20000", 0);
        assert_eq!(
            list.display.len(),
            20_000,
            "every ancestor is kept as context"
        );
    }

    // ── Tag list ──

    fn catalog() -> HashMap<TagId, crate::state::TagDisplayInfo> {
        [
            (1, "temple", "Subject"),
            (2, "Kyoto", "Place"),
            (3, "tea", "Subject"),
            (4, "京都", "Place"),
        ]
        .into_iter()
        .map(|(id, name, group)| {
            (
                t(id),
                crate::state::TagDisplayInfo {
                    name: name.to_string(),
                    group: group.to_string(),
                },
            )
        })
        .collect()
    }

    #[test]
    fn tags_sort_by_count_and_filter_with_prefix_matches_first() {
        let stats = TagStats {
            counts: HashMap::from([(t(1), 5), (t(2), 90), (t(3), 7)]),
            ..TagStats::default()
        };
        let rows = build_tag_rows(&catalog(), Some(&stats));
        let order: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            order,
            ["Kyoto", "tea", "temple", "京都"],
            "count desc, unknown counts last"
        );
        assert_eq!(rows[3].count, Some(0));
        let shown = |q: &str| -> Vec<&str> {
            filter_tag_rows(&rows, q)
                .iter()
                .map(|&i| rows[i as usize].name.as_str())
                .collect()
        };
        assert_eq!(shown("te"), ["tea", "temple"]);
        assert_eq!(
            shown("place"),
            ["Kyoto", "京都"],
            "the group name matches too"
        );
        assert_eq!(shown("京"), ["京都"]);
        // Without stats the counts are unknown, not zero.
        let loading = build_tag_rows(&catalog(), None);
        assert!(loading.iter().all(|r| r.count.is_none()));
    }

    // ── Tag filter editing ──

    #[test]
    fn reading_a_filter_yields_chips_and_the_match_mode() {
        let preds = vec![
            TagPredicate::Has(t(1)),
            TagPredicate::Not(t(2)),
            TagPredicate::Untagged,
        ];
        let view = read_tag_filter(&preds);
        assert_eq!(view.mode, TagMatchMode::All);
        assert_eq!(
            view.chips,
            [
                TagChip::Tag {
                    id: t(1),
                    excluded: false,
                    exact: false,
                },
                TagChip::Tag {
                    id: t(2),
                    excluded: true,
                    exact: false,
                },
                TagChip::Untagged,
            ]
        );
        let exact_view =
            read_tag_filter(&[TagPredicate::HasExact(t(3)), TagPredicate::NotExact(t(4))]);
        assert_eq!(
            exact_view.chips,
            [
                TagChip::Tag {
                    id: t(3),
                    excluded: false,
                    exact: true,
                },
                TagChip::Tag {
                    id: t(4),
                    excluded: true,
                    exact: true,
                },
            ]
        );
        let any = read_tag_filter(&[TagPredicate::AnyOf(vec![t(1), t(2)])]);
        assert_eq!(any.mode, TagMatchMode::Any);
        assert_eq!(any.included(), 2);
        assert!(
            read_tag_filter(&[TagPredicate::AnyOf(vec![])])
                .chips
                .is_empty()
        );
        assert_eq!(
            read_tag_filter(&[TagPredicate::AllOf(vec![t(1), t(2)])]).included(),
            2
        );
    }

    fn state_with_tags() -> DesktopState {
        let mut s = DesktopState::default();
        for id in [1u32, 2, 3, 9] {
            s.tag_catalog.insert(
                t(id),
                crate::state::TagDisplayInfo {
                    name: format!("tag{id}"),
                    group: "g".into(),
                },
            );
        }
        s
    }

    #[test]
    fn toggling_adds_then_removes_and_keeps_other_predicates() {
        let mut s = state_with_tags();
        s.filter.tags = vec![TagPredicate::Untagged];
        s.switcher_toggle_tag(t(1));
        assert_eq!(
            s.filter.tags,
            [TagPredicate::Untagged, TagPredicate::Has(t(1))]
        );
        s.switcher_toggle_tag(t(1));
        assert_eq!(s.filter.tags, [TagPredicate::Untagged]);
        // An excluded tag is "in the filter" too: a click removes it.
        s.tag_filter_toggle_exclude(t(2));
        assert_eq!(
            s.tag_filter_mark(t(2)),
            Some(crate::filter_ui::TagMark::Exclude)
        );
        s.switcher_toggle_tag(t(2));
        assert_eq!(s.filter.tags, [TagPredicate::Untagged]);
    }

    #[test]
    fn adding_in_any_mode_joins_the_any_group() {
        let mut s = state_with_tags();
        s.filter.tags = vec![
            TagPredicate::AnyOf(vec![t(1), t(2)]),
            TagPredicate::Not(t(9)),
        ];
        s.switcher_toggle_tag(t(3));
        assert_eq!(
            s.filter.tags,
            [
                TagPredicate::AnyOf(vec![t(1), t(2), t(3)]),
                TagPredicate::Not(t(9))
            ]
        );
    }

    #[test]
    fn removing_never_leaves_an_empty_any_of() {
        let mut s = state_with_tags();
        s.filter.tags = vec![TagPredicate::AnyOf(vec![t(1)]), TagPredicate::Has(t(2))];
        s.switcher_remove_tag(t(1));
        assert_eq!(s.filter.tags, [TagPredicate::Has(t(2))]);
        s.filter.tags = vec![TagPredicate::AnyOf(vec![t(1), t(2)])];
        s.switcher_remove_tag(t(1));
        assert!(
            s.filter
                .tags
                .iter()
                .all(|p| !matches!(p, TagPredicate::AnyOf(ids) if ids.is_empty())),
            "{:?}",
            s.filter.tags
        );
        assert_eq!(tag_filter_view(&s).state_of(t(2)), Some(false));
        assert_eq!(tag_filter_view(&s).state_of(t(1)), None);
    }

    #[test]
    fn flipping_swaps_include_and_exclude() {
        let mut s = state_with_tags();
        s.filter.tags = vec![TagPredicate::Has(t(1)), TagPredicate::Has(t(2))];
        s.switcher_flip_tag(t(1));
        assert_eq!(tag_filter_view(&s).state_of(t(1)), Some(true));
        assert_eq!(tag_filter_view(&s).state_of(t(2)), Some(false));
        s.switcher_flip_tag(t(1));
        assert_eq!(tag_filter_view(&s).state_of(t(1)), Some(false));
        // Flipping an included member of an Any group pulls it out of the group.
        s.filter.tags = vec![TagPredicate::AnyOf(vec![t(1), t(2)])];
        s.filter_ui.tag_any = true;
        s.switcher_flip_tag(t(1));
        assert_eq!(tag_filter_view(&s).state_of(t(1)), Some(true));
        assert_eq!(tag_filter_view(&s).state_of(t(2)), Some(false));
        // Not in the filter: nothing happens.
        let before = s.filter.tags.clone();
        s.switcher_flip_tag(t(3));
        assert_eq!(s.filter.tags, before);
    }

    #[test]
    fn excluding_a_tag_from_the_keyboard_excludes_it_once() {
        let mut s = state_with_tags();
        s.switcher_exclude_tag(t(9));
        assert_eq!(s.filter.tags, [TagPredicate::Not(t(9))]);
        // Already excluded: stays excluded rather than toggling back out.
        s.switcher_exclude_tag(t(9));
        assert_eq!(s.filter.tags, [TagPredicate::Not(t(9))]);
        // Included: becomes excluded.
        s.switcher_toggle_tag(t(1));
        s.switcher_exclude_tag(t(1));
        assert_eq!(tag_filter_view(&s).state_of(t(1)), Some(true));
    }

    #[test]
    fn switching_the_mode_round_trips_and_keeps_exclusions() {
        let mut s = state_with_tags();
        s.filter.tags = vec![
            TagPredicate::Has(t(1)),
            TagPredicate::Not(t(9)),
            TagPredicate::Has(t(2)),
            TagPredicate::Untagged,
        ];
        s.switcher_set_match_mode(TagMatchMode::Any);
        let view = tag_filter_view(&s);
        assert_eq!(view.mode, TagMatchMode::Any);
        assert!(
            s.filter
                .tags
                .contains(&TagPredicate::AnyOf(vec![t(1), t(2)]))
        );
        assert!(s.filter.tags.contains(&TagPredicate::Not(t(9))));
        assert!(s.filter.tags.contains(&TagPredicate::Untagged));
        s.switcher_set_match_mode(TagMatchMode::All);
        assert_eq!(tag_filter_view(&s).mode, TagMatchMode::All);
        assert!(s.filter.tags.contains(&TagPredicate::Has(t(1))));
        assert!(s.filter.tags.contains(&TagPredicate::Has(t(2))));
        assert!(s.filter.tags.contains(&TagPredicate::Not(t(9))));
        assert!(s.filter.tags.contains(&TagPredicate::Untagged));
        // The mode is shared with the header filter bar and survives a single included tag.
        s.switcher_clear_tag_filter();
        s.switcher_toggle_tag(t(1));
        s.switcher_set_match_mode(TagMatchMode::Any);
        assert_eq!(tag_filter_view(&s).mode, TagMatchMode::Any);
        assert!(s.tag_filter_parts().2, "the header bar sees Any too");
    }

    #[test]
    fn state_edits_drive_the_shared_filter() {
        let mut s = state_with_tags();
        s.switcher_toggle_tag(t(1));
        assert_eq!(s.filter.tags, [TagPredicate::Has(t(1))]);
        s.switcher_flip_tag(t(1));
        assert_eq!(s.filter.tags, [TagPredicate::Not(t(1))]);
        s.switcher_remove_tag(t(1));
        assert!(s.filter.tags.is_empty());
        s.filter.tags = vec![TagPredicate::Untagged];
        s.switcher_remove_untagged();
        assert!(s.filter.tags.is_empty());
        s.filter.tags = vec![TagPredicate::Has(t(1)), TagPredicate::Has(t(2))];
        s.switcher_clear_tag_filter();
        assert!(s.filter.tags.is_empty());
    }

    #[test]
    fn tabs_cycle_both_ways() {
        assert_eq!(SwitcherTab::Folders.next(), SwitcherTab::Tags);
        assert_eq!(SwitcherTab::SmartFolders.next(), SwitcherTab::Folders);
        assert_eq!(SwitcherTab::Folders.prev(), SwitcherTab::SmartFolders);
        for tab in SwitcherTab::ALL {
            assert_eq!(tab.next().prev(), tab);
        }
    }

    #[test]
    fn twelve_thousand_tags_sort_once_and_typing_only_refilters() {
        let mut s = DesktopState::default();
        for i in 0..12_000u32 {
            s.tag_catalog.insert(
                TagId(i + 1),
                crate::state::TagDisplayInfo {
                    name: format!("tag {i:05}"),
                    group: format!("group {}", i % 40),
                },
            );
        }
        let started = std::time::Instant::now();
        let first = tag_list(&s);
        let built = started.elapsed();
        assert_eq!(first.display.len(), 12_000);
        s.quick_switcher.query = "tag 0012".into();
        let started = std::time::Instant::now();
        let second = tag_list(&s);
        let refiltered = started.elapsed();
        assert_eq!(
            second.display.len(),
            12,
            "tag 00120..00129, 00012 and 10012"
        );
        assert!(
            Rc::ptr_eq(&first.rows, &second.rows),
            "base rows are reused across queries"
        );
        assert_ne!(first.version, second.version);
        assert!(built.as_millis() < 3_000, "base build took {built:?}");
        assert!(refiltered.as_millis() < 500, "refilter took {refiltered:?}");
        // Same query again is one cache hit.
        assert!(Rc::ptr_eq(&second, &tag_list(&s)));
    }

    fn live_state(tag: &str) -> (DesktopState, std::path::PathBuf) {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            folders: boot.folders,
            folder_meta: boot.folder_meta,
            tag_catalog: boot.tag_catalog,
            total_items: boot.total_items,
            active_view: crate::state::ActiveView::AllItems,
            ..DesktopState::default()
        };
        s.refresh_live_query();
        (s, dir)
    }

    #[test]
    fn tag_counts_refresh_after_tagging_within_a_session() {
        let (mut s, dir) = live_state("qs-counts");
        s.open_quick_switcher(SwitcherTab::Tags);
        let before = s.quick_switcher.tag_stats.clone().expect("stats loaded");
        s.close_quick_switcher();
        // Tagging through the app does not bump `tags_browser_rev`…
        let rev = s.tags_browser_rev;
        let tag = s
            .apply_items_add_tag(
                &[phoenix_core::ItemId(1), phoenix_core::ItemId(2)],
                "brand-new",
            )
            .expect("tag created");
        // …yet the next open must show the new count.
        s.tags_browser_rev = rev;
        s.open_quick_switcher(SwitcherTab::Tags);
        let after = s.quick_switcher.tag_stats.clone().expect("stats loaded");
        assert_eq!(before.counts.get(&tag), None);
        assert_eq!(after.counts.get(&tag), Some(&2), "{:?}", after.counts);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cold_and_warm_tag_counts_agree_and_skip_suggested_tags() {
        let (s, dir) = live_state("qs-cold");
        let lib = s.live_library.clone().unwrap();
        let tag = lib
            .batch_add_tag(&[phoenix_core::ItemId(1)], "counted", 1)
            .expect("tag");
        // One AI-suggested assignment: not a count in the catalog, so not one in SQL either.
        lib.insert_suggested_tag_for_test(phoenix_core::ItemId(2), tag);
        let cold = lib.tag_counts_from_sql();
        assert_eq!(
            cold.get(&tag),
            Some(&1),
            "suggested assignments are not counted"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_a_folder_from_the_switcher_closes_the_viewer() {
        let (mut s, dir) = live_state("qs-viewer");
        let folder = s.folders.first().map(|f| f.id).expect("a folder");
        s.select_single(phoenix_core::ItemId(1));
        s.viewer_open = true;
        // State only the viewer's own close tidies up: a crop waiting to open, the loupe.
        s.viewer_edit.pending_crop = Some(phoenix_core::ItemId(1));
        s.viewer_loupe_hovering = true;
        s.open_quick_switcher(SwitcherTab::Folders);
        open_folder(&mut s, folder);
        assert!(
            !s.viewer_open,
            "the viewer must not outlive the list it was opened on"
        );
        assert!(
            s.viewer_edit.pending_crop.is_none(),
            "the crop session ended with the viewer"
        );
        assert!(!s.viewer_loupe_hovering && !s.viewer_loupe_active);
        assert!(!s.quick_switcher.open);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_folder_list_follows_an_in_place_rename_that_bumped_a_revision() {
        let (mut s, dir) = live_state("qs-rename");
        let id = s.folders.first().map(|f| f.id).expect("a folder");
        let names = |s: &DesktopState| -> Vec<String> {
            let list = folder_list(s);
            list.display
                .iter()
                .map(|d| list.index.rows[d.idx as usize].name.clone())
                .collect()
        };
        assert!(!names(&s).iter().any(|n| n == "Renamed in place"));
        // The rename call sites flag the sidebar rows (`touch_folder_rows`) or the whole tree
        // (`touch_folder_tree`); the key is those revisions, never a pass over every name.
        s.folders.iter_mut().find(|f| f.id == id).unwrap().name = "Renamed in place".into();
        s.touch_folder_rows();
        assert!(
            names(&s).iter().any(|n| n == "Renamed in place"),
            "tree revision moved"
        );
        s.folders.iter_mut().find(|f| f.id == id).unwrap().name = "Renamed again".into();
        s.touch_folder_tree();
        assert!(
            names(&s).iter().any(|n| n == "Renamed again"),
            "data revision moved"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The list cache is keyed on revisions, not on a hash of all 54k folder names: a repeated
    /// `folder_list` call (every frame while the switcher is open) is O(1) and returns the very
    /// same list.
    #[test]
    fn folder_list_does_not_scan_the_folders_on_a_cache_hit() {
        let folders = (1..=54_000u32)
            .map(|n| phoenix_core::Folder {
                id: FolderId(n),
                eagle_id: None,
                parent_id: (n > 1).then_some(FolderId(1)),
                name: format!("Folder number {n} with a longish name"),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            })
            .collect();
        let mut s = DesktopState {
            folders,
            ..DesktopState::default()
        };
        s.touch_folder_tree();
        let first = folder_list(&s);
        let started = std::time::Instant::now();
        for _ in 0..2_000 {
            assert!(Rc::ptr_eq(&first, &folder_list(&s)));
        }
        // Hashing 54k names (~2 MB) per call would take seconds for 2,000 calls.
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "2,000 cached lookups took {:?}",
            started.elapsed()
        );
    }
}
