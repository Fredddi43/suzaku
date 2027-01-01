//! Left folder & smart-collection navigation sidebar (D34, `docs/design/browse.html`).
//!
//! A crisp `240px` native desktop rail that sits directly on the window canvas
//! (`theme.sidebar`, no raised surface box) and is separated from the main pane by a crisp
//! 1 px vertical hairline. Top to bottom: the 42 pt Suzaku brand header (leaving room for the
//! macOS traffic lights), the compact jump finder, the two-tier smart collections (`All`,
//! `Recent`, `Unsorted`, `Favourites` | `All Tags`, `Untagged`, `Duplicates`, `Random Folder`,
//! `Trash`), the collapsible saved Smart Folders, the collapsible pinned-folder shortcuts, the
//! folder tree, a pinned 30 pt `Filter folders…` input (the Eagle-style bottom filter that makes
//! a 54k-folder library navigable) and a docked 34 pt status footer carrying the
//! running tagging status (quiet when idle), the `Pair Suzaku Mobile` and Settings buttons.
//!
//! The tree is an arbitrary-depth forest: **every** folder row, at any depth, shows a
//! clickable expand/collapse caret when it has children, a folder icon (or its cover once
//! decoded), the name and the accurate recursive item count, and **every** click opens the
//! folder through [`DesktopState::open_folder_generic`] — there is no category / creator / set
//! depth assumption. Rows come from [`flatten_visible_folder_rows`] and are rendered through
//! `El::virtual_rows`, so only rows intersecting the viewport are materialized. Every smart
//! view clears the flags the previous view left behind and re-runs
//! [`DesktopState::refresh_live_query`] so a live SQLite library shows exactly the filtered
//! page.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::f32::consts::PI;
use std::rc::Rc;

use phoenix_core::{
    Folder, FolderId, ItemId, MediaKind, SortDir, SortKey, TagGroup, TagId, TagPredicate,
};
use rune::{
    Align, Beat, Color, Cx, DragPayload, Easing, El, FileDialogOptions, GrowthSpec, Key, KeyEvent,
    PayloadHoverPhase, PointerPress, PopupItem, PopupMenu, ScrollSpec, Sequence, Side, SurfaceFit,
    TextEdit, Transition, Tx, col, el, icon, row, text, text_input,
};
use rune_kit::{ScrollBar, ScrollBarStyle};

use crate::assets;
use crate::dialogs::Dialog;
use crate::grid::FolderOpenExt;
use crate::panel_dock::{DockHeader, DockPanel};
use crate::prefs_ext::{FolderDoubleClick, FolderTreeSort};
use crate::state::{
    ActiveView, DesktopState, SmartFolderPreset, folder_marquee_phases, folder_marquee_travel,
};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, STATUS_BAR_HEIGHT, STATUS_ICON, TOOLBAR_HEIGHT, TYPE_BODY, TYPE_BODY_MEDIUM,
    TYPE_BODY_SEMIBOLD, TYPE_CONTROL, TYPE_CONTROL_MEDIUM, TYPE_MICRO, TYPE_MICRO_SEMIBOLD,
    TYPE_MICRO_TABULAR, rgba,
};

/// Height of every navigation row in points (crisp native desktop rail rhythm).
const ROW_HEIGHT: f32 = 26.0;
/// Sidebar width in points: comfortable room for nested folder names while keeping media dominant.
#[cfg(test)]
pub(crate) const SIDEBAR_WIDTH: f32 = 240.0;
/// Height of a compact Smart Folder row in points.
const SMART_FOLDER_ROW_H: f32 = 25.0;
/// Width of the collapsed rail in points: one crisp column of chrome.
pub const COLLAPSED_WIDTH: f32 = 38.0;
/// Horizontal step for each nesting level in the folder tree.
const INDENT_STEP: f32 = 12.0;
/// Deepest nesting level that still draws an indent guide: a row never builds more than this
/// many guide strokes, however deep the folder chain (the rail is only 240 pt wide).
const MAX_INDENT_GUIDES: u32 = 18;
/// Body padding on each side of the rail (hover pills inset from the pane edge).
const BODY_PAD: f32 = 8.0;
/// Largest the pinned-set section may take, in points: beyond it the pins scroll within
/// the section instead of consuming the rail and starving the folder tree.
const PINNED_MAX_H: f32 = 136.0;
/// Largest the hierarchical tag-tree section may take, in points, before scrolling internally.
const TAGS_TREE_MAX_H: f32 = 180.0;
/// Blank room below the last folder row, clear of the 20 pt bottom fade.
const TREE_END_PAD: f32 = 24.0;
/// Height of the fade (and the end padding it covers) at the foot of the scrolling top section.
const TOP_FADE_H: f32 = 18.0;

/// Smallest usable folder-tree viewport, in points.
const TREE_MIN_H: f32 = 160.0;
/// Height of the search/jump finder and of the bottom folder filter, in points.
const FIND_HEIGHT: f32 = 28.0;
const FILTER_HEIGHT: f32 = 30.0;
/// Height of the running-job line above the footer.
const ACTIVITY_ROW_H: f32 = 26.0;
/// Longest accepted folder-filter text.
const FILTER_MAX_LEN: usize = 128;
/// Name given to a folder created from the sidebar.
const NEW_FOLDER_NAME: &str = "New Folder";
/// Icon sizes: smart rows read at 16 px, folder rows at 15 px.
const SMART_ICON: f32 = ui::ICON_ROW;
const FOLDER_ICON: f32 = 15.0;

/// A single visible folder-tree row.
///
/// Rows are plain values so the tree can be windowed by `El::virtual_rows`: the
/// flattener never materializes rows hidden by a collapsed ancestor or excluded by the
/// jump filter, and never recurses (arbitrarily deep forests are safe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleFolderRow {
    pub folder_id: FolderId,
    /// Nesting depth: `0` for top-level folders.
    pub depth: u32,
    /// Children are shown below this row (an expanded branch, or a jump filter whose
    /// matching descendants are all revealed).
    pub expanded: bool,
    pub has_children: bool,
    pub name: String,
    pub item_count: u32,
    pub unseen_count: u32,
    pub pinned: bool,
}

/// Flattens the folder forest into the rows that are actually visible, in display order.
///
/// - Collapsed branches contribute only their own row: children are walked only when the
///   parent's id is in `expanded`.
/// - A non-empty `jump_filter` switches to type-to-jump mode: expansion is ignored, every
///   folder matching case-insensitively is shown, matching descendants are revealed, and
///   non-matching ancestors are kept as context so the branch reads naturally.
/// - Iterative throughout (explicit stacks, reverse-preorder subtree aggregation), so
///   deep chains and 50k+-folder forests cannot overflow the stack.
pub fn flatten_visible_folder_rows(
    folders: &[Folder],
    expanded: &HashSet<FolderId>,
    jump_filter: &str,
) -> Vec<VisibleFolderRow> {
    flatten_visible_folder_rows_sorted(folders, expanded, jump_filter, FolderTreeSort::Manual)
}

/// Sibling order key for [`FolderTreeSort`]: `(primary, name, id)`, ascending.
fn folder_sort_key(f: &Folder, sort: FolderTreeSort) -> (i64, String, u32) {
    let primary = match sort {
        FolderTreeSort::Manual => i64::from(f.sort_order),
        FolderTreeSort::Name => 0,
        FolderTreeSort::MostItems => -i64::from(f.item_count),
        FolderTreeSort::Recent => -f.modified_at_ms,
    };
    (primary, f.name.to_lowercase(), f.id.0)
}

/// [`flatten_visible_folder_rows`] with a chosen sibling order.
pub fn flatten_visible_folder_rows_sorted(
    folders: &[Folder],
    expanded: &HashSet<FolderId>,
    jump_filter: &str,
    sort: FolderTreeSort,
) -> Vec<VisibleFolderRow> {
    if folders.is_empty() {
        return Vec::new();
    }

    let mut by_id: HashMap<FolderId, usize> = HashMap::with_capacity(folders.len());
    for (i, f) in folders.iter().enumerate() {
        by_id.insert(f.id, i);
    }

    let filter = jump_filter.trim().to_lowercase();
    if filter.is_empty() {
        return flatten_expanded(folders, &by_id, expanded, sort);
    }

    let mut children: HashMap<FolderId, Vec<usize>> = HashMap::with_capacity(folders.len());
    let mut roots: Vec<usize> = Vec::new();
    for (i, f) in folders.iter().enumerate() {
        match f.parent_id {
            Some(parent) if parent != f.id && by_id.contains_key(&parent) => {
                children.entry(parent).or_default().push(i);
            }
            _ => roots.push(i),
        }
    }

    roots.sort_by_cached_key(|&i| folder_sort_key(&folders[i], sort));
    for kids in children.values_mut() {
        kids.sort_by_cached_key(|&i| folder_sort_key(&folders[i], sort));
    }

    flatten_filtered(folders, &by_id, &children, &roots, &filter, sort)
}

fn flatten_expanded(
    folders: &[Folder],
    by_id: &HashMap<FolderId, usize>,
    expanded: &HashSet<FolderId>,
    sort: FolderTreeSort,
) -> Vec<VisibleFolderRow> {
    crate::tree_walk::flatten_expanded_tree(
        folders.iter().map(|f| (f.id, f.parent_id)),
        expanded,
        |ids| {
            ids.sort_by_cached_key(|id| {
                by_id
                    .get(id)
                    .map(|&slot| folder_sort_key(&folders[slot], sort))
            });
        },
    )
    .into_iter()
    .filter_map(|node| {
        let f = &folders[*by_id.get(&node.id)?];
        Some(VisibleFolderRow {
            folder_id: node.id,
            depth: node.depth,
            expanded: node.expanded,
            has_children: node.has_children,
            name: f.name.clone(),
            item_count: f.item_count,
            unseen_count: f.unseen_count,
            pinned: f.pinned,
        })
    })
    .collect()
}

fn flatten_filtered(
    folders: &[Folder],
    by_id: &HashMap<FolderId, usize>,
    children: &HashMap<FolderId, Vec<usize>>,
    roots: &[usize],
    filter: &str,
    sort: FolderTreeSort,
) -> Vec<VisibleFolderRow> {
    let n = folders.len();
    let mut matches = vec![false; n];
    for (i, f) in folders.iter().enumerate() {
        matches[i] = f.name.to_lowercase().contains(filter);
    }

    // Reverse-preorder subtree aggregation: descendants finalize before ancestors, so no
    // recursion is needed and a 50k-deep chain (or a parent cycle) cannot overflow or loop.
    let mut subtree_match = vec![false; n];
    let mut seen_walk = vec![false; n];
    let mut order: Vec<usize> = Vec::with_capacity(n);
    let mut walk: Vec<usize> = Vec::with_capacity(n);
    walk.extend(roots.iter().rev().copied());
    while let Some(i) = walk.pop() {
        if seen_walk[i] {
            continue;
        }
        seen_walk[i] = true;
        order.push(i);
        if let Some(kids) = children.get(&folders[i].id) {
            for &k in kids.iter().rev() {
                if !seen_walk[k] {
                    walk.push(k);
                }
            }
        }
    }
    for &i in order.iter().rev() {
        if matches[i] {
            subtree_match[i] = true;
        } else if let Some(kids) = children.get(&folders[i].id) {
            subtree_match[i] = kids.iter().any(|&k| subtree_match[k]);
        }
    }

    let mut rows = Vec::new();
    let mut visited: HashSet<FolderId> = HashSet::new();
    let mut stack: Vec<(FolderId, u32)> = Vec::new();
    for &r in roots.iter().rev() {
        if subtree_match[r] {
            stack.push((folders[r].id, 0));
        }
    }
    while let Some((id, depth)) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some(&slot) = by_id.get(&id) else {
            continue;
        };
        let f = &folders[slot];
        let kids = children.get(&id).map(|v| v.as_slice()).unwrap_or(&[]);
        let has_children = !kids.is_empty();
        let revealed = kids.iter().any(|&k| subtree_match[k]);
        rows.push(VisibleFolderRow {
            folder_id: id,
            depth,
            expanded: revealed,
            has_children,
            name: f.name.clone(),
            item_count: f.item_count,
            unseen_count: f.unseen_count,
            pinned: f.pinned,
        });
        if revealed {
            for &k in kids.iter().rev() {
                if subtree_match[k] && !visited.contains(&folders[k].id) {
                    stack.push((folders[k].id, depth + 1));
                }
            }
        }
    }

    // Surface any matching folders trapped in disconnected 2+ node corrupt parent cycles at
    // depth 0, matching the unfiltered `flatten_expanded` fallback.
    if order.len() < n {
        let raw_parent: HashMap<FolderId, Option<FolderId>> =
            folders.iter().map(|f| (f.id, f.parent_id)).collect();
        let reachable: HashSet<FolderId> = order.iter().map(|&i| folders[i].id).collect();
        let mut cyclic = crate::tree_walk::collect_cyclic_orphans(&raw_parent, &reachable);
        cyclic.sort_by_cached_key(|id| {
            by_id
                .get(id)
                .map(|&slot| folder_sort_key(&folders[slot], sort))
        });
        for id in cyclic {
            let Some(&slot) = by_id.get(&id) else {
                continue;
            };
            if !matches[slot] || !visited.insert(id) {
                continue;
            }
            let f = &folders[slot];
            let has_children = children.get(&id).is_some_and(|k| !k.is_empty());
            rows.push(VisibleFolderRow {
                folder_id: id,
                depth: 0,
                expanded: false,
                has_children,
                name: f.name.clone(),
                item_count: f.item_count,
                unseen_count: f.unseen_count,
                pinned: f.pinned,
            });
        }
    }
    rows
}

/// Formats a count with thousands separators (`1,502,652`), matching D34's trailing row
/// counts.
pub(crate) fn format_count(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.char_indices() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Everything the flattened rows depend on that can be checked without walking the forest.
///
/// `revision` ([`DesktopState::folder_tree_revision`]) covers in-place edits of `folders`;
/// the rest cross-checks the cheap parts, so replacing the vector, adding a folder, growing or
/// shrinking the expanded set or typing a filter invalidates the cache even if a call site
/// forgot to bump the revision. Every `sidebar_expanded` insert/remove calls
/// `DesktopState::touch_folder_tree`, which is what covers swaps of equal size.
#[derive(Clone, PartialEq, Eq)]
struct RowsKey {
    folders_ptr: usize,
    folders_len: usize,
    first: Option<FolderId>,
    last: Option<FolderId>,
    revision: u64,
    filter: String,
    expanded_len: usize,
    sort: FolderTreeSort,
}

impl RowsKey {
    fn of(state: &DesktopState, filter: &str) -> Self {
        Self {
            folders_ptr: state.folders.as_ptr() as usize,
            folders_len: state.folders.len(),
            first: state.folders.first().map(|f| f.id),
            last: state.folders.last().map(|f| f.id),
            revision: state.folder_tree_revision,
            filter: filter.to_string(),
            expanded_len: state.sidebar_expanded.len(),
            sort: state.prefs.sidebar.folder_sort,
        }
    }
}

thread_local! {
    /// The last flattened rows, keyed by [`RowsKey`]. The UI runs on one thread; a cache hit
    /// is a `Rc` clone instead of a 54k-folder sort every frame.
    static ROWS_CACHE: RefCell<Option<(RowsKey, Rc<Vec<VisibleFolderRow>>)>> =
        const { RefCell::new(None) };
}

/// The visible folder rows for the current tree state, flattened only when something that
/// feeds them changed since the previous call.
pub(crate) fn visible_folder_rows(state: &DesktopState) -> Rc<Vec<VisibleFolderRow>> {
    let filter = effective_filter(state);
    let key = RowsKey::of(state, filter);
    ROWS_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((cached, rows)) = cache.as_ref()
            && *cached == key
        {
            return Rc::clone(rows);
        }
        let rows = Rc::new(flatten_visible_folder_rows_sorted(
            &state.folders,
            &state.sidebar_expanded,
            filter,
            state.prefs.sidebar.folder_sort,
        ));
        *cache = Some((key, Rc::clone(&rows)));
        rows
    })
}

/// The text that currently filters the folder tree: the bottom `Filter folders…` input wins
/// over the top finder's type-to-jump text. Both are trimmed; empty means "no filter".
fn effective_filter(state: &DesktopState) -> &str {
    let query = state.folder_filter_query.trim();
    if query.is_empty() {
        state.sidebar_jump.trim()
    } else {
        query
    }
}

/// The sidebar's smart collections, for active-state highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Collection {
    All,
    Recent,
    Unsorted,
    Favourites,
    Random,
    Untagged,
    Tags,
    Duplicates,
    Trash,
}

/// Which smart collection (if any) the current query describes. Folder selection wins:
/// the collection rows never highlight while a folder is open.
fn active_collection(state: &DesktopState) -> Option<Collection> {
    if state.active_view == ActiveView::Board
        || state.active_folder.is_some()
        || state.active_smart_folder.is_some()
        || state.active_tag_group.is_some()
    {
        return None;
    }
    if state.active_view == ActiveView::Duplicates {
        return Some(Collection::Duplicates);
    }
    if state.trash_view {
        return Some(Collection::Trash);
    }
    if state.untagged_only {
        return Some(Collection::Untagged);
    }
    if state.tags_browser_open {
        return Some(Collection::Tags);
    }
    if state.unsorted_only {
        return Some(Collection::Unsorted);
    }
    if state.filter.favourite_only {
        return Some(Collection::Favourites);
    }
    match state.active_view {
        ActiveView::SetsGrid => {
            if matches!(state.sort_key, SortKey::Random(_)) {
                Some(Collection::Random)
            } else {
                None
            }
        }
        ActiveView::SetDetail | ActiveView::Board => None,
        ActiveView::AllItems | ActiveView::Duplicates => match state.sort_key {
            SortKey::ModifiedAt => Some(Collection::Recent),
            SortKey::Random(_) => Some(Collection::Random),
            _ => Some(Collection::All),
        },
    }
}

/// Clears every folder / filter criterion so a smart collection starts cleanly from the whole
/// library without leaking stale tag, extension, color, OKLab, or search filters.
fn reset_filters(state: &mut DesktopState) {
    state.active_folder = None;
    state.clear_filter_criteria();
}

/// Clears the Eagle/Muse smart-view flags a previous collection may have left set, so the
/// next row never inherits `Trash`, `Untagged`, `All Tags`, `Unsorted` or a Smart Folder.
fn clear_smart_flags(state: &mut DesktopState) {
    state.trash_view = false;
    state.untagged_only = false;
    state.unsorted_only = false;
    state.tags_browser_open = false;
    state.active_smart_folder = None;
    state.active_tag_group = None;
    state.clear_filter_criteria();
}

/// Starts a smart-view switch: records the location being left on the back stack and drops
/// every folder / flag filter the previous view set.
fn begin_smart_view(state: &mut DesktopState) {
    state.push_nav_history();
    state.cancel_board_crop();
    state.reset_folder_unlock_prompt();
    reset_filters(state);
    clear_smart_flags(state);
}

/// Re-runs the active live-library query after a smart-view switch.
fn refresh(state: &mut DesktopState) {
    state.refresh_live_query();
}

pub(crate) fn open_all_items(state: &mut DesktopState) {
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    state.sort_key = SortKey::CreatedAt;
    state.sort_dir = SortDir::Desc;
    refresh(state);
}

pub(crate) fn open_recent(state: &mut DesktopState) {
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    state.sort_key = SortKey::ModifiedAt;
    state.sort_dir = SortDir::Desc;
    refresh(state);
}

pub(crate) fn open_unsorted(state: &mut DesktopState) {
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    // Unfiled items carry no manual folder order; the flag is what filters the query, the
    // sort key only keeps them in their hand-arranged order.
    state.unsorted_only = true;
    state.sort_key = SortKey::ManualFolderOrder;
    state.sort_dir = SortDir::Desc;
    refresh(state);
}

pub(crate) fn open_favourites(state: &mut DesktopState) {
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    state.filter.favourite_only = true;
    state.sort_key = SortKey::CreatedAt;
    state.sort_dir = SortDir::Desc;
    refresh(state);
}

/// Picks a random folder that actually holds items, never `exclude` (the folder the user is
/// already looking at) unless it is the only candidate. `seed` makes the pick deterministic
/// for tests; the UI seeds it from the clock.
#[cfg(test)]
fn pick_random_folder(
    folders: &[Folder],
    exclude: Option<FolderId>,
    seed: u64,
) -> Option<FolderId> {
    let mut candidates: Vec<FolderId> = folders
        .iter()
        .filter(|f| f.item_count > 0 && !f.is_password_protected() && Some(f.id) != exclude)
        .map(|f| f.id)
        .collect();
    if candidates.is_empty() {
        candidates = folders
            .iter()
            .filter(|f| f.item_count > 0 && !f.is_password_protected())
            .map(|f| f.id)
            .collect();
    }
    if candidates.is_empty() {
        return None;
    }
    // A cheap integer mix so consecutive nanosecond seeds don't walk the list in order.
    let mixed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 17;
    Some(candidates[(mixed % candidates.len() as u64) as usize])
}

/// Up to `n` distinct folders out of `candidates`, in random order. Used to pick the Random
/// Folder pool ahead of the click.
pub(crate) fn pick_distinct(mut candidates: Vec<FolderId>, n: usize, seed: u64) -> Vec<FolderId> {
    let mut picked = Vec::new();
    let mut state = seed | 1;
    while picked.len() < n && !candidates.is_empty() {
        // xorshift64: cheap, and consecutive clock seeds do not walk the list in order.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        picked.push(candidates.swap_remove((state % candidates.len() as u64) as usize));
    }
    picked
}

pub(crate) fn clock_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

/// `Random folder`: jumps into a real random folder that has items (any depth), through the
/// same generic open path as a click. With no folder holding items it shuffles the whole
/// library (`AllItems` with a random sort) instead of landing on an empty grid.
fn pick_random_unlocked_folder(
    state: &DesktopState,
    exclude: Option<FolderId>,
    seed: u64,
) -> Option<FolderId> {
    let mut fallback = Vec::new();
    let mut candidates = Vec::new();
    for f in &state.folders {
        if f.item_count == 0 || state.is_folder_locked(f.id) {
            continue;
        }
        fallback.push(f.id);
        if Some(f.id) != exclude {
            candidates.push(f.id);
        }
    }
    let pool = if candidates.is_empty() {
        &fallback
    } else {
        &candidates
    };
    if pool.is_empty() {
        return None;
    }
    let mixed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 17;
    Some(pool[(mixed % pool.len() as u64) as usize])
}

pub(crate) fn open_random_folder(state: &mut DesktopState) {
    let current = state.active_folder;
    let seed = clock_seed();
    // Pick directly from the in-memory folder tree (sub-millisecond even for 54k folders)
    // instead of running `ORDER BY RANDOM() LIMIT 1` over millions of `item_folders` rows.
    // The prewarmed pool first: its first screens are already resolved and decoding.
    let pick = state
        .take_random_pick(current)
        .filter(|fid| !state.is_folder_locked(*fid))
        .or_else(|| pick_random_unlocked_folder(state, current, seed));
    if let Some(folder) = pick {
        reveal_folder(state, folder);
        // Through `open_folder`: a filter left over from the previous view (a tag, a rating, a
        // Smart Folder) must not hide the random folder's items.
        open_folder(state, folder);
        return;
    }
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    state.sort_key = SortKey::Random(seed);
    state.sort_dir = SortDir::Desc;
    refresh(state);
}

/// A random live photo of the open library (excluding currently locked folders): from the warm
/// in-memory catalog on a live library (never a SQL scan), from the resident rows otherwise
/// (demo and headless runs).
fn pick_random_image(state: &DesktopState, seed: u64) -> Option<ItemId> {
    let locked_folders = state.locked_folder_ids_set();
    if let Some(lib) = &state.live_library {
        return lib.random_live_image(seed, &locked_folders);
    }
    let photos: Vec<ItemId> = state
        .store
        .resident()
        .filter(|item| {
            matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage)
                && !item.folders.iter().any(|fid| locked_folders.contains(fid))
        })
        .map(|item| item.id)
        .collect();
    let mixed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 17;
    (!photos.is_empty()).then(|| photos[(mixed % photos.len() as u64) as usize])
}

/// `Random Image`: opens a random photo of the library (never one in the Trash) in the viewer.
/// If the open view does not hold it the library switches to All first; the viewer opens once
/// that snapshot has landed ([`DesktopState::finish_random_image`]).
pub(crate) fn open_random_image(state: &mut DesktopState) {
    let Some(id) = (!state.trash_view)
        .then(|| pick_random_image(state, clock_seed()))
        .flatten()
    else {
        state.status_toast_filter = None;
        state.status_toast = Some(
            if state
                .live_library
                .as_ref()
                .is_some_and(|lib| !lib.is_catalog_ready())
            {
                "The library is still loading — try again in a moment".to_string()
            } else {
                "No images in this library".to_string()
            },
        );
        return;
    };
    let snapshot = state.store.snapshot();
    let held = !state.trash_view && snapshot.has_lookup() && snapshot.index_of(id).is_some();
    if !held {
        open_all_items(state);
    }
    state.pending_random_image = Some((id, std::time::Instant::now()));
    state.finish_random_image();
}

/// Eagle's `Untagged`: every item without a single tag, across the whole library.
pub(crate) fn open_untagged(state: &mut DesktopState) {
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    state.untagged_only = true;
    state.sort_key = SortKey::CreatedAt;
    state.sort_dir = SortDir::Desc;
    refresh(state);
}

/// Eagle's `All Tags`: opens the tag browser over the whole library (loads tags off-thread).
pub(crate) fn open_tags_browser(state: &mut DesktopState) {
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    state.tags_browser_open = true;
    state.sort_key = SortKey::CreatedAt;
    state.sort_dir = SortDir::Desc;
    state.ensure_tags_browser_loaded();
    refresh(state);
}

/// Duplicate finder: clears the smart-view flags, then lets the state scan the library.
fn open_duplicates(state: &mut DesktopState) {
    reset_filters(state);
    clear_smart_flags(state);
    state.open_duplicates_view();
}

/// Eagle's `Trash`: soft-deleted items only (source files on disk are never touched).
pub(crate) fn open_trash(state: &mut DesktopState) {
    begin_smart_view(state);
    state.active_view = ActiveView::AllItems;
    state.trash_view = true;
    state.sort_key = SortKey::CreatedAt;
    state.sort_dir = SortDir::Desc;
    refresh(state);
}

/// Opens any folder at any depth: always the generic folder view, never a depth-derived
/// sets grid. Clears the stale smart-view filters first (`open_folder_generic` only resets
/// the collection flags).
pub(crate) fn open_folder(state: &mut DesktopState, folder: FolderId) {
    clear_smart_flags(state);
    state.filter.favourite_only = false;
    state.filter.unseen_only = false;
    state.open_folder_generic(folder);
}

fn toggle_folder(state: &mut DesktopState, folder: FolderId) {
    if !state.sidebar_expanded.remove(&folder) {
        state.sidebar_expanded.insert(folder);
    }
    state.touch_folder_rows();
}

/// Expands every ancestor of `folder` so its row is visible in the tree. Walks the parent
/// chain once (cycle-guarded), O(depth) using the O(1) `FolderIndex`.
pub(crate) fn reveal_folder(state: &mut DesktopState, folder: FolderId) {
    let mut seen: HashSet<FolderId> = HashSet::new();
    let mut current = folder;
    let mut changed = false;
    while seen.insert(current) {
        match state.folder(current).and_then(|f| f.parent_id) {
            Some(parent) => {
                if state.sidebar_expanded.insert(parent) {
                    changed = true;
                }
                current = parent;
            }
            None => break,
        }
    }
    if changed {
        state.touch_folder_rows();
    }
}

/// Pins or unpins a folder (persisted in a live library, in memory otherwise).
fn toggle_pinned(state: &mut DesktopState, folder: FolderId) {
    if state.reject_if_read_only("pin folders") {
        return;
    }
    let Some(idx) = state.folders.iter().position(|f| f.id == folder) else {
        return;
    };
    let pinned = !state.folders[idx].pinned;
    if let Some(lib) = &state.live_library
        && lib.toggle_folder_pinned(folder, pinned).is_err()
    {
        state.status_toast = Some("Could not update the pinned folder".to_string());
        return;
    }
    state.folders[idx].pinned = pinned;
    state.touch_folder_tree();
    state.status_toast = Some(if pinned {
        format!("Pinned “{}”", state.folders[idx].name)
    } else {
        format!("Unpinned “{}”", state.folders[idx].name)
    });
}

/// Creates a folder named [`NEW_FOLDER_NAME`] under `parent` (`None` = top level). A live
/// library persists it (Phoenix's own database only); a demo library keeps it in memory.
/// Either way the new row lands in `state.folders` and the parent is expanded so it shows.
fn create_folder(state: &mut DesktopState, parent: Option<FolderId>) -> Option<FolderId> {
    if state.reject_if_read_only("create folders") {
        return None;
    }
    let folder = if let Some(lib) = state.live_library.clone() {
        match lib.create_folder(NEW_FOLDER_NAME, parent) {
            Ok(folder) => folder,
            Err(err) => {
                state.status_toast = Some(format!("Could not create folder: {err}"));
                return None;
            }
        }
    } else {
        let id = state
            .folders
            .iter()
            .map(|f| f.id.0)
            .max()
            .map_or(1, |m| m + 1);
        let sort_order = state
            .folders
            .iter()
            .filter(|f| f.parent_id == parent)
            .map(|f| f.sort_order)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: parent,
            name: NEW_FOLDER_NAME.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: None,
        }
    };
    let id = folder.id;
    state.folders.push(folder);
    state.touch_folder_tree();
    if let Some(parent) = parent {
        if let Some(meta) = state.folder_meta.get_mut(&parent) {
            meta.child_count += 1;
            meta.set_count += 1;
            meta.has_children = true;
        }
        reveal_folder(state, id);
    }
    state.status_toast = Some(format!("Created folder “{NEW_FOLDER_NAME}”"));
    Some(id)
}

/// A folder's custom glyph tint (the sidebar `Folder Color` submenu).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FolderTint {
    Blue,
    Indigo,
    Violet,
    Emerald,
    Amber,
    Rose,
    Slate,
}

impl FolderTint {
    const ALL: [FolderTint; 7] = [
        Self::Blue,
        Self::Indigo,
        Self::Violet,
        Self::Emerald,
        Self::Amber,
        Self::Rose,
        Self::Slate,
    ];

    /// Stable id used in menu entries and the persisted file.
    fn id(self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Indigo => "indigo",
            Self::Violet => "violet",
            Self::Emerald => "emerald",
            Self::Amber => "amber",
            Self::Rose => "rose",
            Self::Slate => "slate",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Blue => "Blue",
            Self::Indigo => "Indigo",
            Self::Violet => "Violet",
            Self::Emerald => "Emerald",
            Self::Amber => "Amber",
            Self::Rose => "Rose",
            Self::Slate => "Slate",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tint| tint.id() == id)
    }

    /// Canonical `#RRGGBB` string persisted via `LiveLibrary::set_folder_color`.
    fn hex(self) -> &'static str {
        match self {
            Self::Blue => "#3B82F6",
            Self::Indigo => "#6366F1",
            Self::Violet => "#8B5CF6",
            Self::Emerald => "#10B981",
            Self::Amber => "#F59E0B",
            Self::Rose => "#F43F5E",
            Self::Slate => "#64748B",
        }
    }

    fn from_hex(hex: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|tint| tint.hex().eq_ignore_ascii_case(hex))
    }

    fn color(self) -> Color {
        match self {
            Self::Blue => rgba(59, 130, 246, 1.0),
            Self::Indigo => rgba(99, 102, 241, 1.0),
            Self::Violet => rgba(139, 92, 246, 1.0),
            Self::Emerald => rgba(16, 185, 129, 1.0),
            Self::Amber => rgba(245, 158, 11, 1.0),
            Self::Rose => rgba(244, 63, 94, 1.0),
            Self::Slate => rgba(100, 116, 139, 1.0),
        }
    }
}

/// Per-library folder tints. A live library stores them in SQLite (`schema_meta.folder_colors_json`)
/// via `LiveLibrary::set_folder_color` / `folder_colors`; demo libraries keep them in memory.
/// Cached on the UI thread per open library so sidebar rendering never hits SQLite.
#[derive(Debug, Default)]
struct FolderTints {
    /// The database path of the open library (`None` for a demo library).
    library: Option<std::path::PathBuf>,
    loaded: bool,
    tints: HashMap<u32, FolderTint>,
}

thread_local! {
    static FOLDER_TINTS: RefCell<FolderTints> = RefCell::new(FolderTints::default());
}

/// Runs `f` on the tint map of the open library, loading it from `LiveLibrary` on first use.
fn with_folder_tints<R>(state: &DesktopState, f: impl FnOnce(&mut FolderTints) -> R) -> R {
    let key = state.live_library.as_ref().map(|lib| lib.db_path.clone());
    FOLDER_TINTS.with(|cell| {
        let mut tints = cell.borrow_mut();
        if !tints.loaded || tints.library != key {
            let loaded_tints = state
                .live_library
                .as_ref()
                .map(|lib| {
                    lib.folder_colors()
                        .into_iter()
                        .filter_map(|(id, hex)| Some((id.0, FolderTint::from_hex(&hex)?)))
                        .collect()
                })
                .unwrap_or_default();
            *tints = FolderTints {
                library: key,
                loaded: true,
                tints: loaded_tints,
            };
        }
        f(&mut tints)
    })
}

/// The custom tint of `folder`, if any.
fn folder_tint(state: &DesktopState, folder: FolderId) -> Option<FolderTint> {
    with_folder_tints(state, |tints| tints.tints.get(&folder.0).copied())
}

/// The resolved custom tint `Color` of `folder`, if any (reused by folder headers & cards).
pub(crate) fn folder_tint_color(state: &DesktopState, folder: FolderId) -> Option<Color> {
    folder_tint(state, folder).map(FolderTint::color)
}

/// The resolved custom folder icon of `folder`, if any.
fn folder_custom_icon(
    state: &DesktopState,
    folder: FolderId,
) -> Option<crate::folder_icons::FolderIcon> {
    let raw = state.folder(folder).and_then(|f| f.icon());
    crate::folder_icons::FolderIcon::resolve(raw.as_deref())
}

/// Sets (or with `None` clears) the custom icon of `folder` and persists it in
/// `folders.eagle_extra_json` for a live library (without clobbering sibling keys).
fn set_folder_icon(
    state: &mut DesktopState,
    folder: FolderId,
    icon: Option<crate::folder_icons::FolderIcon>,
) {
    if state.reject_if_read_only("change folder icons") {
        return;
    }
    if state.is_folder_locked(folder) {
        state.status_toast =
            Some("Unlock the password-protected folder before changing its icon".to_string());
        return;
    }
    let icon_id = icon.map(|i| i.id().to_string());
    let saved: Result<Option<String>, String> = if let Some(lib) = state.live_library.as_ref() {
        lib.set_folder_icon(folder, icon_id)
            .map_err(|err| err.to_string())
    } else {
        let existing = state
            .folder(folder)
            .and_then(|f| f.eagle_extra_json.as_deref());
        phoenix_core::Folder::set_extra_json_icon(existing, icon_id.as_deref())
            .map_err(|err| err.to_string())
    };
    if let Ok(updated_extra) = &saved
        && let Some(row) = state.folders.iter_mut().find(|f| f.id == folder)
    {
        row.eagle_extra_json = updated_extra.clone();
    }
    state.touch_folder_rows();
    state.status_toast = Some(if saved.is_err() {
        "Could not save the folder icon".to_string()
    } else {
        match icon {
            Some(icon) => format!("Folder icon: {}", icon.label()),
            None => "Folder icon reset".to_string(),
        }
    });
}

/// Sets (or with `None` clears) the tint of `folder` and persists it for a live library.
fn set_folder_tint(state: &mut DesktopState, folder: FolderId, tint: Option<FolderTint>) {
    if state.reject_if_read_only("recolor folders") {
        return;
    }
    let saved: Result<(), String> = if let Some(lib) = state.live_library.as_ref() {
        lib.set_folder_color(folder, tint.map(|t| t.hex().to_string()))
            .map_err(|err| err.to_string())
    } else {
        Ok(())
    };
    if saved.is_ok() {
        with_folder_tints(state, |tints| match tint {
            Some(tint) => {
                tints.tints.insert(folder.0, tint);
            }
            None => {
                tints.tints.remove(&folder.0);
            }
        });
    }
    // Repaint the tree rows (the flattened row cache keys on the tree revision).
    state.touch_folder_rows();
    state.status_toast = Some(if saved.is_err() {
        "Could not save the folder color".to_string()
    } else {
        match tint {
            Some(tint) => format!("Folder color: {}", tint.label()),
            None => "Folder color reset".to_string(),
        }
    });
}

/// The native right-click menu for a folder row.
fn folder_context_menu(
    pinned: bool,
    tint: Option<FolderTint>,
    current_icon: Option<crate::folder_icons::FolderIcon>,
    relock_label: Option<&str>,
    can_export: bool,
) -> PopupMenu {
    let mut colors = PopupMenu::new()
        .item(PopupItem::new("color-default", "Default").checked(tint.is_none()))
        .separator();
    for option in FolderTint::ALL {
        colors = colors.item(
            PopupItem::new(format!("color-{}", option.id()), option.label())
                .checked(tint == Some(option)),
        );
    }
    let mut icons = PopupMenu::new()
        .item(PopupItem::new("icon-default", "Default Icon").checked(current_icon.is_none()))
        .separator();
    for option in crate::folder_icons::FolderIcon::ALL {
        icons = icons.item(
            PopupItem::new(format!("icon-{}", option.id()), option.label())
                .checked(current_icon == Some(option)),
        );
    }
    let mut menu = PopupMenu::new().item(PopupItem::new("open", "Open Folder"));
    if let Some(label) = relock_label {
        menu = menu.item(PopupItem::new("relock", label));
    }
    menu = menu
        .separator()
        .item(PopupItem::new("subfolder", "New Subfolder"))
        .item(PopupItem::new("rename", "Rename…"))
        .item(PopupItem::new("move", "Move to Folder…"))
        .item(PopupItem::new(
            "pin",
            if pinned { "Unpin Folder" } else { "Pin Folder" },
        ))
        .submenu("Folder Color", colors);
    if can_export {
        menu = menu.submenu("Folder Icon", icons);
    }
    menu.separator()
        .item(PopupItem::new("export-eaglepack", "Export Folder (.eaglepack)…").enabled(can_export))
        .item(PopupItem::new("copy-name", "Copy Name"))
        .separator()
        .item(PopupItem::new("delete", "Delete Folder…"))
}

/// Opens the folder menu on a right click. Looks the folder up at click time so the pin
/// label and the copied name always match the current state.
fn attach_folder_menu(target: El, folder_id: FolderId) -> El {
    target.on_secondary_press(
        move |state: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
            let Some((name, pinned)) = state.folder(folder_id).map(|f| (f.name.clone(), f.pinned))
            else {
                return;
            };
            let relock_label = state
                .can_relock_folder(folder_id)
                .then(|| state.tr("lock.lock_folder"));
            let can_export = !state.is_folder_locked(folder_id);
            tx.popup_menu(
                folder_context_menu(
                    pinned,
                    folder_tint(state, folder_id),
                    folder_custom_icon(state, folder_id),
                    relock_label,
                    can_export,
                ),
                press,
                move |state: &mut DesktopState, picked: Option<&str>, tx: &mut Tx| match picked {
                    Some("open") => open_folder(state, folder_id),
                    Some("relock") => state.lock_folder_again(folder_id),
                    Some("pin") => toggle_pinned(state, folder_id),
                    Some("subfolder") => {
                        // The new folder is named right away.
                        if let Some(created) = create_folder(state, Some(folder_id)) {
                            state.open_dialog(Dialog::RenameFolder(created));
                        }
                    }
                    Some("rename") => state.open_dialog(Dialog::RenameFolder(folder_id)),
                    Some("move") => state.open_dialog(Dialog::MoveFolder(folder_id)),
                    Some("export-eaglepack") => {
                        state.begin_export_folder_eaglepack(folder_id, tx);
                    }
                    Some("delete") => state.open_dialog(Dialog::DeleteFolder(folder_id)),
                    Some("copy-name") => tx.copy(name),
                    Some("color-default") => set_folder_tint(state, folder_id, None),
                    Some(color) if color.starts_with("color-") => {
                        if let Some(tint) = FolderTint::from_id(&color["color-".len()..]) {
                            set_folder_tint(state, folder_id, Some(tint));
                        }
                    }
                    Some("icon-default") => set_folder_icon(state, folder_id, None),
                    Some(icon_id) if icon_id.starts_with("icon-") => {
                        if let Some(icon) =
                            crate::folder_icons::FolderIcon::from_id(&icon_id["icon-".len()..])
                        {
                            set_folder_icon(state, folder_id, Some(icon));
                        }
                    }
                    _ => {}
                },
            );
        },
    )
}

// ── Smart Folder management ──────────────────────────────────────────────────────────────

/// The right-click menu of a saved Smart Folder row.
fn smart_folder_context_menu() -> PopupMenu {
    PopupMenu::new()
        .item(PopupItem::new("open", "Open Smart Folder"))
        .item(PopupItem::new("edit", "Edit Rules…"))
        .item(PopupItem::new("rename", "Rename Smart Folder…"))
        .item(PopupItem::new("update", "Update from Current Filter"))
        .separator()
        .item(PopupItem::new("delete", "Delete Smart Folder"))
}

/// Opens the Smart Folder menu on a right click.
fn attach_smart_folder_menu(target: El, preset_id: String) -> El {
    target.on_secondary_press(
        move |_: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
            let preset_id = preset_id.clone();
            tx.popup_menu(
                smart_folder_context_menu(),
                press,
                move |state: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| match picked {
                    Some("open") => state.apply_smart_folder(&preset_id),
                    Some("edit") => state.open_edit_smart_folder(&preset_id),
                    Some("rename") => state.open_rename_smart_folder(&preset_id),
                    Some("update") => {
                        state.update_smart_folder_from_filter(&preset_id);
                    }
                    Some("delete") => state.open_delete_smart_folder(&preset_id),
                    _ => {}
                },
            );
        },
    )
}

/// The `3pt` accent bar marking the active sidebar row. Pinned out of flow at the row's
/// leading edge, so activating a row never shifts its icon or text.
fn active_bar() -> El {
    el().pin(Some(2.0), Some(6.0), None, Some(6.0))
        .w(3.0)
        .radius(1.5)
}

/// Shared active/hover styling of the four sidebar row types: selection fill plus the
/// out-of-flow accent bar when active, a hover fill otherwise.
fn row_active_state(row_el: El, active: bool, theme: &PhoenixTheme) -> El {
    let row_el = row_el.token_motion(ui::FEEDBACK);
    if active {
        row_el
            .fill(theme.selrow)
            .hover_fill(theme.selrow)
            .child(active_bar().fill(theme.accent))
    } else {
        row_el.hover_fill(theme.hover)
    }
}

/// Compact 42 pt brand header aligned to the window's global top hairline: the Suzaku app
/// icon (`22×22`, rounded), the library name and the sidebar collapse control. A positive
/// `titlebar_inset` (macOS traffic lights drawn over the content) pushes the brand to the
/// right of the lights so they never collide with the icon.
fn brand_row(state: &DesktopState, theme: &PhoenixTheme, dock: DockHeader) -> El {
    let leading_inset = dock.leading;
    let trailing_inset = dock.trailing;
    let name = crate::state::display_library_name(&state.library_name);
    let badge = el().key("sidebar-brand-icon").size(22.0, 22.0);
    let badge = match assets::phoenix_brand_pixels(theme.dark) {
        Some(pixels) => badge
            .pixels_fit(&pixels, SurfaceFit::Fill)
            .surface_anchor(Align::Center, Align::Center),
        None => badge
            .radius(5.0)
            .clip_rounded(5.0)
            .fill(theme.mark_bg)
            .center()
            .child(icon(&assets::PHOENIX_FLAME, 13.0).color(theme.mark_fg)),
    };
    let left_pad = if leading_inset > 0.0 {
        leading_inset + 8.0
    } else {
        12.0
    };
    let mut bar = row()
        .key("sidebar-brand")
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .pl(left_pad)
        .pr(12.0 + trailing_inset.max(0.0))
        .gap(2.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        // The brand row is part of the window's titlebar band: empty space moves the window
        // (the collapse and dock controls keep their presses).
        .window_drag()
        .on_secondary_press(|s: &mut DesktopState, press, tx| {
            crate::panel_dock::open_dock_menu_at(s, DockPanel::Library, press, tx);
        })
        .child(crate::app_menu::menu_button(state, theme).mr(4.0))
        .child(badge)
        .child(
            text(name)
                .key("sidebar-brand-name")
                .font(TYPE_BODY_SEMIBOLD)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .ml(6.0),
        );
    if trailing_inset <= 0.0 {
        bar = bar
            .child(dock.move_button(DockPanel::Library, theme))
            .child(sidebar_collapse_button(theme));
    }
    bar
}

fn sidebar_collapse_button(theme: &PhoenixTheme) -> El {
    el().key("sidebar-collapse")
        .size(28.0, 28.0)
        .radius(ui::RADIUS_SMALL)
        .center()
        .role("button")
        .label("Hide sidebar")
        .hover_fill(theme.hover)
        .on_press(|s: &mut DesktopState| s.sidebar_collapsed = !s.sidebar_collapsed)
        .child(icon(&assets::SIDEBAR_LEFT, 17.0).color(theme.text_secondary))
}

/// The slim collapsed rail: one 42 pt top cell (part of the titlebar band, so it moves the
/// window) carrying the expand control, flush against the same 1 px split-pane divider the
/// expanded rail draws. Window controls drawn over the rail's leading edge (`leading > 0`, the
/// macOS traffic lights) are wider than the rail, so the expand control drops to a cell
/// directly below the band instead of sitting under them.
fn collapsed_rail(theme: &PhoenixTheme, leading: f32) -> El {
    let expand = el()
        .key("sidebar-collapse")
        .size(28.0, 28.0)
        .radius(ui::RADIUS_SMALL)
        .center()
        .role("button")
        .label("Show sidebar")
        .hover_fill(theme.hover)
        .on_press(|s: &mut DesktopState| s.sidebar_collapsed = false)
        .child(icon(&assets::SIDEBAR_RIGHT, 17.0).color(theme.text_secondary));
    let mut top = row()
        .key("sidebar-rail-top")
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .center()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .window_drag();
    let mut rail = col()
        .key("sidebar")
        .w(COLLAPSED_WIDTH)
        .h_full()
        .fill(theme.sidebar)
        .border_sides([0.0, 1.0, 0.0, 0.0], theme.border);
    if leading > 0.0 {
        rail = rail.child(top).child(
            row()
                .key("sidebar-rail-controls")
                .w_full()
                .h(TOOLBAR_HEIGHT)
                .center()
                .child(expand),
        );
    } else {
        top = top.child(expand);
        rail = rail.child(top);
    }
    rail
}

/// Type-to-jump key handling: printable text grows the jump filter, Backspace trims it
/// and Escape clears it. Returns whether the key was consumed.
fn handle_jump_key(state: &mut DesktopState, ev: &KeyEvent) -> bool {
    match &ev.key {
        Key::Text(chars) => {
            state.sidebar_jump.push_str(chars);
            true
        }
        Key::Backspace => {
            state.sidebar_jump.pop();
            true
        }
        Key::Escape => {
            state.sidebar_jump.clear();
            true
        }
        _ => false,
    }
}

fn find_row(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let filtering = !state.sidebar_jump.trim().is_empty();
    let label = if filtering {
        state.sidebar_jump.trim().to_string()
    } else {
        "Search or jump…".to_string()
    };
    // Focusable and keyboard-driven: clicking the finder and typing populates
    // `sidebar_jump`, which filters the folder tree (type-to-jump, D34). With no jump
    // filter running, pressing the field hands off to the command palette. Single-line
    // `TYPE_CONTROL` text in a `center_y` row keeps the label optically centred.
    let mut el_row = row()
        .key("sidebar-find")
        .h(FIND_HEIGHT)
        .w_full()
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(10.0)
        .continuous_corners()
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .role("search")
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .on_key(|s: &mut DesktopState, ev: &KeyEvent, _| handle_jump_key(s, ev))
        .on_press(|s: &mut DesktopState| {
            if s.sidebar_jump.trim().is_empty() {
                s.command_palette_open = true;
            }
        })
        .child(icon(&assets::SEARCH, 15.0).color(theme.text_tertiary))
        .child(
            text(label)
                .key("sidebar-find-label")
                .font(TYPE_CONTROL)
                .color(if filtering {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                })
                .truncate()
                .grow(1.0),
        );
    if filtering {
        el_row = el_row.child(
            text("clear")
                .key("sidebar-find-clear")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .on_press(|s: &mut DesktopState| s.sidebar_jump.clear()),
        );
    } else {
        el_row = el_row.child(
            el().key("sidebar-find-kbd")
                .h(18.0)
                .px(5.0)
                .radius(4.0)
                .center()
                .fill(theme.surface_elevated)
                .border(1.0, theme.border)
                .child(text("Ctrl K").font(TYPE_MICRO).color(theme.text_tertiary)),
        );
    }
    el_row
}

/// The pinned bottom `Filter folders…` input (Eagle's bottom `Filter`): a crisp 30 pt field
/// with a magnifier, a tight single-line `TYPE_CONTROL` input centred in the row, and a
/// clear (`×`) button while a query is active. Every edit mirrors into
/// `state.folder_filter_query`, which `sidebar_view` feeds straight into
/// [`flatten_visible_folder_rows`], so typing narrows the whole forest instantly.
fn folder_filter_bar(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut field = row()
        .key("sidebar-folder-filter")
        .w_full()
        .h(FILTER_HEIGHT)
        .px(8.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .child(icon(&assets::SEARCH, ui::ICON_INLINE).color(theme.text_tertiary))
        .child(
            text_input(&state.folder_filter_edit, TYPE_CONTROL)
                .key("sidebar-folder-filter-input")
                .single_line()
                .max_len(FILTER_MAX_LEN)
                .grow(1.0)
                .min_w(0.0)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .focus_ring(2.0, 1.0, theme.selection)
                .label("Filter folders")
                .placeholder("Filter folders…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(theme.accent.alpha(0.25))
                .on_edit(|s: &mut DesktopState| &mut s.folder_filter_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.folder_filter_query.clone_from(&s.folder_filter_edit.text);
                }),
        );
    if !state.folder_filter_query.is_empty() {
        field = field.child(
            el().key("sidebar-folder-filter-clear")
                .size(18.0, 18.0)
                .radius(4.0)
                .center()
                .role("button")
                .label("Clear folder filter")
                .hover_fill(theme.ctl_strong)
                .on_press(|s: &mut DesktopState| {
                    s.folder_filter_query.clear();
                    s.folder_filter_edit = TextEdit::default();
                })
                .child(icon(&assets::X_MARK, 10.0).color(theme.text_tertiary)),
        );
    }
    col()
        .key("sidebar-folder-filter-wrap")
        .w_full()
        .px(BODY_PAD)
        .pt(7.0)
        .pb(7.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(field)
}

fn smart_row(
    key_name: &'static str,
    label: &str,
    glyph: &'static rune::Icon,
    count: Option<u32>,
    active: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let mut base = row()
        .key(key_name)
        .label(label)
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .h(ROW_HEIGHT)
        .w_full()
        .px(8.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .press_scale(0.96)
        .on_press(on_press);
    base = row_active_state(base, active, theme);
    base = base
        .child(
            icon(glyph, SMART_ICON)
                .key(format!("{key_name}-icon"))
                .color(if active {
                    theme.accent
                } else {
                    theme.text_tertiary
                }),
        )
        .child(
            text(label)
                .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                .color(if active {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })
                .truncate()
                .grow(1.0),
        );
    match count {
        Some(n) => base.child(
            text(format_count(n))
                .key(format!("{key_name}-count"))
                .font(TYPE_MICRO_TABULAR)
                .color(if active {
                    theme.text_secondary
                } else {
                    theme.text_tertiary
                }),
        ),
        None => base,
    }
}

/// A saved Eagle Smart Folder preset: a compact `26px` row with the funnel-folder glyph,
/// applying the preset's rating/kind/orientation filter to the live library on click.
fn smart_folder_row(
    preset: &SmartFolderPreset,
    active: bool,
    count: Option<u32>,
    note: Option<&str>,
    theme: &PhoenixTheme,
) -> El {
    let preset_id = preset.id.clone();
    let r = row()
        .key(format!("smart-folder-{}", preset.id))
        .h(SMART_FOLDER_ROW_H)
        .w_full()
        .px(8.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .label(preset.name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .on_press(move |s: &mut DesktopState| s.apply_smart_folder(&preset_id));
    // An imported Eagle smart folder whose import dropped rules says which ones.
    let r = match note {
        Some(note) => r.help(format!(
            "Imported from Eagle. These rules could not be carried over, so this Smart Folder \
             may show more items than Eagle's:\n{note}"
        )),
        None => r,
    };
    let r = attach_smart_folder_menu(row_active_state(r, active, theme), preset.id.clone());
    let r = r
        .child(
            // The same 16 pt icon column as the smart rows above and the pinned rows below.
            el().size(SMART_ICON, SMART_ICON).center().child(
                icon(&assets::SMART_FOLDER, FOLDER_ICON).color(if active {
                    theme.accent
                } else {
                    theme.text_tertiary
                }),
            ),
        )
        .child(
            text(preset.name.clone())
                .key(format!("smart-folder-name-{}", preset.id))
                .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                .color(if active {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })
                .truncate()
                .grow(1.0),
        );
    match count {
        Some(n) => r.child(
            text(format_count(n))
                .key(format!("smart-folder-count-{}", preset.id))
                .font(TYPE_MICRO_TABULAR)
                .color(if active {
                    theme.text_secondary
                } else {
                    theme.text_tertiary
                }),
        ),
        None => r,
    }
}

fn board_row(
    state: &DesktopState,
    board: &phoenix_core::Moodboard,
    active: bool,
    show_counts: bool,
    theme: &PhoenixTheme,
) -> El {
    let board_id = board.id.clone();
    let menu_board_id = board.id.clone();
    let count = u32::try_from(state.visible_items_in_board(board)).unwrap_or(u32::MAX);
    let r = row()
        .key(format!("board-row-{}", board.id))
        .h(SMART_FOLDER_ROW_H)
        .w_full()
        .px(8.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .label(board.name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .on_press(move |s: &mut DesktopState| s.open_board(&board_id));
    let r = row_active_state(r, active, theme).on_secondary_press(
        move |s: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
            let writable = !s.is_read_only();
            let menu = PopupMenu::new()
                .item(PopupItem::new("open", "Open Board"))
                .item(PopupItem::new("arrange", "Auto-Arrange Grid").enabled(writable))
                .separator()
                .item(PopupItem::new("rename", "Rename Board…").enabled(writable))
                .item(PopupItem::new("delete", "Delete Board…").enabled(writable));
            let target = menu_board_id.clone();
            crate::popup::file_menu(s, tx, menu, press, move |s, picked, _| match picked {
                Some("open") => s.open_board(&target),
                Some("arrange") => {
                    s.open_board(&target);
                    s.auto_arrange_active_board();
                }
                Some("rename") => {
                    s.open_rename_board(&target);
                }
                Some("delete") => {
                    s.open_delete_board(&target);
                }
                _ => {}
            });
        },
    );
    let r = r
        .child(el().size(SMART_ICON, SMART_ICON).center().child(
            icon(&assets::SQUARES_FOUR, FOLDER_ICON).color(if active {
                theme.accent
            } else {
                theme.text_tertiary
            }),
        ))
        .child(
            text(board.name.clone())
                .key(format!("board-row-name-{}", board.id))
                .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                .color(if active {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })
                .truncate()
                .grow(1.0),
        );
    if show_counts {
        r.child(
            text(format_count(count))
                .key(format!("board-row-count-{}", board.id))
                .font(TYPE_MICRO_TABULAR)
                .color(if active {
                    theme.text_secondary
                } else {
                    theme.text_tertiary
                }),
        )
    } else {
        r
    }
}

/// Trailing `+` button of a section header: element key, a11y label, press action.
type HeaderAdd = (&'static str, &'static str, fn(&mut DesktopState));

/// Optional disclosure toggle on a section header: `(collapsed, toggle_fn)`.
type HeaderToggle = (bool, fn(&mut DesktopState));

/// A quiet section divider between distinct navigation groups inside the sidebar body.
fn sidebar_divider(key_name: &'static str, theme: &PhoenixTheme) -> El {
    el().key(key_name)
        .w_full()
        .h(1.0)
        .my(5.0)
        .fill(theme.border)
}

/// A section label with optional disclosure toggle, right-aligned count, and `+` action.
fn section_header(
    key_name: &'static str,
    label: String,
    count: Option<u32>,
    toggle: Option<HeaderToggle>,
    add: Option<HeaderAdd>,
    theme: &PhoenixTheme,
) -> El {
    let mut title_row = row()
        .key(format!("{key_name}-lead"))
        .grow(1.0)
        .min_w(0.0)
        .gap(ui::GAP_ROW)
        .center_y();
    if let Some((collapsed, on_toggle)) = toggle {
        title_row = title_row
            .role("button")
            .label(if collapsed {
                format!("Expand {label}")
            } else {
                format!("Collapse {label}")
            })
            .radius(4.0)
            .hover_fill(theme.hover)
            .on_press(on_toggle)
            .child(
                // The chevron sits in the row icons' 16 pt column and the title starts where
                // the row labels do, so a header and its rows share two vertical lines.
                el().key(format!("{key_name}-chevron"))
                    .size(SMART_ICON, SMART_ICON)
                    .center()
                    .child(
                        icon(
                            if collapsed {
                                &assets::CARET_RIGHT
                            } else {
                                &assets::CARET_DOWN
                            },
                            10.0,
                        )
                        .color(theme.text_tertiary),
                    ),
            );
    } else {
        // No toggle (Folders): an empty chevron column keeps the title on the same line.
        title_row = title_row.child(
            el().key(format!("{key_name}-chevron-gap"))
                .size(SMART_ICON, SMART_ICON),
        );
    }
    title_row = title_row.child(
        text(label)
            .key(format!("{key_name}-text"))
            .font(ui::TYPE_META_SEMIBOLD)
            .color(theme.text_secondary)
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
    );

    let mut header = row()
        .key(key_name)
        .w_full()
        .mt(6.0)
        .pt(7.0)
        .pb(3.0)
        .px(8.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(title_row);

    if let Some(n) = count {
        header = header.child(
            text(format_count(n))
                .key(format!("{key_name}-count"))
                .font(TYPE_MICRO_TABULAR)
                .color(theme.text_tertiary),
        );
    }
    if let Some((button_key, button_label, on_press)) = add {
        header = header.child(
            el().key(button_key)
                .size(20.0, 20.0)
                .radius(4.0)
                .center()
                .role("button")
                .label(button_label)
                .hover_fill(theme.hover)
                .on_press(on_press)
                .child(icon(&assets::PLUS, 12.0).color(theme.text_tertiary)),
        );
    }
    header
}

/// `18×18` rounded `4px` cover avatar for pinned folders. Shows the decoded cover photo when
/// resident, or a crisp tinted folder badge instead of a blank empty square.
fn avatar_el(
    state: &DesktopState,
    folder_id: FolderId,
    active: bool,
    key: String,
    theme: &PhoenixTheme,
) -> El {
    let locked = state.is_folder_locked(folder_id);
    let custom_icon = (!locked)
        .then(|| folder_custom_icon(state, folder_id))
        .flatten();
    if let Some(custom) = custom_icon {
        return el()
            .key(key)
            .size(PINNED_AVATAR, PINNED_AVATAR)
            .center()
            .child(
                icon(custom.glyph(), FOLDER_ICON).color(match folder_tint(state, folder_id) {
                    Some(tint) => tint.color(),
                    None if active => theme.accent,
                    None => theme.text_tertiary,
                }),
            );
    }
    let cover = (!locked)
        .then(|| {
            state
                .folder_meta
                .get(&folder_id)
                .and_then(|m| m.cover_path.as_deref())
                .and_then(assets::load_cover_cached)
        })
        .flatten();
    match cover {
        Some(pixels) => el()
            .key(key)
            .size(PINNED_AVATAR, PINNED_AVATAR)
            .radius(4.0)
            .clip_rounded(4.0)
            .fill(theme.cell)
            .pixels_fit(&pixels, SurfaceFit::Fill)
            .surface_anchor(Align::Center, Align::Start)
            .border(
                if folder_tint(state, folder_id).is_some() {
                    1.5
                } else {
                    1.0
                },
                folder_tint(state, folder_id)
                    .map(FolderTint::color)
                    .unwrap_or(theme.img_outline),
            ),
        None => {
            let glyph = if locked { &assets::LOCK } else { &assets::PIN };
            el().key(key)
                .size(PINNED_AVATAR, PINNED_AVATAR)
                .center()
                .child(
                    icon(glyph, FOLDER_ICON).color(match folder_tint(state, folder_id) {
                        Some(tint) => tint.color(),
                        None if active => theme.accent,
                        None => theme.text_tertiary,
                    }),
                )
        }
    }
}

/// Width of the chevron column the folder names are indented by.
const CHEVRON_COLUMN: f32 = 14.0;
/// The chevron's `22×28` hit box: wider and taller than its column, centred on it through
/// negative margins so names stay on the indent grid.
const CHEVRON_HIT: (f32, f32) = (22.0, 28.0);

/// A crisp 11 px caret inside a `22×28` hit target that still occupies only the 14 pt column,
/// so names stay on the indent grid; only folders with children get the clickable caret.
fn chevron_el(descriptor: &VisibleFolderRow, theme: &PhoenixTheme) -> El {
    let folder_id = descriptor.folder_id;
    let (hit_w, hit_h) = CHEVRON_HIT;
    let mut base = el()
        .key(format!("folder-chevron-{}", folder_id.0))
        .size(hit_w, hit_h)
        .mx(-(hit_w - CHEVRON_COLUMN) * 0.5)
        .my(-(hit_h - ROW_HEIGHT) * 0.5)
        .radius(4.0)
        .center();
    if descriptor.has_children {
        let glyph = if descriptor.expanded {
            &assets::CARET_DOWN
        } else {
            &assets::CARET_RIGHT
        };
        base = base
            .role("button")
            .label(if descriptor.expanded {
                "Collapse folder"
            } else {
                "Expand folder"
            })
            .hover_fill(theme.hover)
            .on_press(move |s: &mut DesktopState| toggle_folder(s, folder_id))
            .child(icon(glyph, 11.0).color(theme.text_tertiary));
    }
    base
}

/// The 15 pt folder glyph column: the folder's cover once it is already decoded, an open
/// folder icon when expanded, or a simple folder icon otherwise.
fn folder_glyph_el(
    state: &DesktopState,
    descriptor: &VisibleFolderRow,
    active: bool,
    theme: &PhoenixTheme,
) -> El {
    let folder_id = descriptor.folder_id;
    let locked = state.is_folder_locked(folder_id);
    let unlocked_vault = !locked && state.is_folder_directly_unlocked(folder_id);
    let tint = folder_tint(state, folder_id);
    let custom_icon = (!locked && !unlocked_vault)
        .then(|| folder_custom_icon(state, folder_id))
        .flatten();
    if let Some(custom) = custom_icon {
        return el()
            .key(format!("folder-glyph-{}", folder_id.0))
            .size(FOLDER_ICON, FOLDER_ICON)
            .center()
            .child(
                icon(custom.glyph(), FOLDER_ICON)
                    .key(format!("folder-glyph-icon-{}", folder_id.0))
                    .label(custom.label())
                    .color(match tint {
                        Some(tint) => tint.color(),
                        None if active => theme.accent,
                        None if descriptor.has_children => theme.text_primary,
                        None => theme.text_tertiary,
                    }),
            );
    }
    let cover = (!locked)
        .then(|| {
            state
                .folder_meta
                .get(&folder_id)
                .and_then(|m| m.cover_path.as_deref())
                .and_then(assets::load_cover_cached)
        })
        .flatten();
    match cover {
        Some(pixels) => {
            let radius = if descriptor.has_children {
                FOLDER_ICON * 0.5
            } else {
                3.0
            };
            let mut avatar = el()
                .key(format!("folder-avatar-{}", folder_id.0))
                .size(FOLDER_ICON, FOLDER_ICON)
                .radius(radius)
                .clip_rounded(radius)
                .fill(theme.cell)
                .pixels_fit(&pixels, SurfaceFit::Fill)
                .surface_anchor(Align::Center, Align::Start);
            if let Some(tint) = tint {
                avatar = avatar.border(1.5, tint.color());
            }
            avatar
        }
        None => {
            let (glyph, glyph_label) = if locked {
                (&assets::LOCK, "Locked")
            } else if state.is_folder_directly_unlocked(folder_id) {
                (&assets::LOCK_OPEN, "Unlocked")
            } else if descriptor.expanded {
                (&assets::FOLDER_OPEN, "Folder")
            } else {
                (&assets::FOLDER_SIMPLE, "Folder")
            };
            el().key(format!("folder-glyph-{}", folder_id.0))
                .size(FOLDER_ICON, FOLDER_ICON)
                .center()
                .child(
                    icon(glyph, FOLDER_ICON)
                        .key(format!("folder-glyph-icon-{}", folder_id.0))
                        .label(glyph_label)
                        .color(match tint {
                            Some(tint) => tint.color(),
                            None if active => theme.accent,
                            None if locked || descriptor.has_children => theme.text_primary,
                            None => theme.text_tertiary,
                        }),
                )
        }
    }
}

/// Folder-row geometry the name label's room is derived from (kept beside the row builders).
const FOLDER_ROW_PAD_R: f32 = 18.0;
const FOLDER_ROW_GAP: f32 = 5.0;
const FOLDER_NAME_LEAD: f32 = 1.0;
const PINNED_ROW_PAD_L: f32 = 8.0;
const PINNED_ROW_GAP: f32 = 8.0;
/// The pinned-row avatar fills the same 16 pt icon column as the smart rows, so every label of
/// the rail starts on one line.
const PINNED_AVATAR: f32 = SMART_ICON;

/// Laid-out width of `s` in `style`, as the runtime will set it.
fn text_width(s: &str, style: rune::TextStyle) -> f32 {
    rune::text::measure(s, &[], style, None).0
}

/// Width of one sidebar row's content box (the rail minus its body padding).
fn row_content_width(state: &DesktopState) -> f32 {
    state.sidebar_width - 2.0 * BODY_PAD
}

/// Room for a folder-tree row's name between its glyph and the trailing count: everything the
/// row lays out around the label (indent, chevron column, glyph, gaps, count, right padding).
fn folder_label_room(state: &DesktopState, depth: u32, count: &str) -> f32 {
    let indent = 6.0 + depth as f32 * INDENT_STEP;
    row_content_width(state)
        - indent
        - FOLDER_ROW_PAD_R
        - CHEVRON_COLUMN
        - FOLDER_ICON
        - text_width(count, TYPE_MICRO_TABULAR)
        - 3.0 * FOLDER_ROW_GAP
        - FOLDER_NAME_LEAD
}

/// Room for a pinned row's name between its avatar and the trailing count.
/// Whether the Pinned list scrolls (more rows than its height cap): then its always-visible
/// scrollbar takes room from the rows' right edge.
fn pinned_scrolls(state: &DesktopState) -> bool {
    state.pinned_folder_ids().len() as f32 * ROW_HEIGHT > PINNED_MAX_H
}

/// The right padding of a pinned row: the smart rows' 8 pt unless the list scrolls.
fn pinned_row_pad_r(scrolls: bool) -> f32 {
    if scrolls { FOLDER_ROW_PAD_R } else { 8.0 }
}

fn pinned_label_room(state: &DesktopState, count: &str) -> f32 {
    row_content_width(state)
        - PINNED_ROW_PAD_L
        - pinned_row_pad_r(pinned_scrolls(state))
        - PINNED_AVATAR
        - text_width(count, TYPE_MICRO_TABULAR)
        - 2.0 * PINNED_ROW_GAP
}

/// The selected folder's marquee travel in the folder tree (`0.0` when it fits, when nothing
/// is selected, or while the rail is collapsed).
#[cfg(test)]
pub(crate) fn active_folder_marquee_travel(state: &DesktopState) -> f32 {
    if state.sidebar_collapsed {
        return 0.0;
    }
    let Some(active) = state.active_folder else {
        return 0.0;
    };
    let rows = visible_folder_rows(state);
    let Some(row) = rows.iter().find(|row| row.folder_id == active) else {
        return 0.0;
    };
    let room = folder_label_room(state, row.depth, &format_count(row.item_count));
    folder_marquee_travel(text_width(&row.name, TYPE_BODY_MEDIUM), room)
}

thread_local! {
    /// Interned marquee keyframe tracks by travel (whole points; travel is rounded to
    /// `FOLDER_MARQUEE_STEP`, so the set stays small).
    static MARQUEE_TRACKS: RefCell<HashMap<u32, &'static [Beat]>> = RefCell::new(HashMap::new());
}

/// The repeating keyframe track for a `travel`-point marquee: hold, linear pan left, hold,
/// linear glide back — the same piecewise curve as [`folder_marquee_offset`].
fn marquee_track(travel: f32) -> &'static [Beat] {
    let key = travel.round().max(1.0) as u32;
    MARQUEE_TRACKS.with(|cache| {
        *cache.borrow_mut().entry(key).or_insert_with(|| {
            let travel = key as f32;
            let [hold, pan, hold_end, back] = folder_marquee_phases(travel);
            let beats = vec![
                Beat::new(0.0),
                Beat::new(hold).easing(Easing::LINEAR),
                Beat::new(hold + pan)
                    .translate(-travel, 0.0)
                    .easing(Easing::LINEAR),
                Beat::new(hold + pan + hold_end)
                    .translate(-travel, 0.0)
                    .easing(Easing::LINEAR),
                Beat::new(hold + pan + hold_end + back).easing(Easing::LINEAR),
            ];
            Box::leak(beats.into_boxed_slice())
        })
    })
}

/// A folder name label. Short names (and every unselected row) are plain truncating text;
/// the selected row's overflowing name sits full-length inside a clipping box that fills
/// exactly the label's slot and pans on a gentle repeating marquee (never over the glyph or
/// the count).
fn folder_name_label(
    key: String,
    name: &str,
    active: bool,
    travel: f32,
    theme: &PhoenixTheme,
) -> El {
    let font = if active { TYPE_BODY_MEDIUM } else { TYPE_BODY };
    let color = if active {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    if travel <= 0.0 {
        return text(name.to_string())
            .key(key)
            .font(font)
            .color(color)
            .grow(1.0)
            .min_w(0.0)
            .truncate();
    }
    let width = text_width(name, font).ceil() + 1.0;
    el().key(format!("{key}-clip"))
        .grow(1.0)
        .min_w(0.0)
        .clip_soft(0.0)
        .child(
            text(name.to_string())
                .key(format!("{key}-marquee-{}", travel.round() as u32))
                .font(font)
                .color(color)
                .w(width)
                .sequence(Sequence::new(marquee_track(travel)).repeating()),
        )
        .label(name.to_string())
}

/// X offset (from the row's left edge) of the guide stroke under the chevron of the ancestor
/// at `level`: the centre of that ancestor's 14 pt chevron column, minus half the 1 pt stroke.
fn indent_guide_x(level: u32) -> f32 {
    6.0 + level as f32 * INDENT_STEP + CHEVRON_COLUMN * 0.5 - 0.5
}

/// One hairline per ancestor level of a row (VS Code style indent guides). Rows are contiguous
/// (`virtual_rows`, no gap) so the strokes of adjacent rows join into one vertical line; a
/// stroke only exists on rows below an expanded ancestor, because a row is only visible then.
/// Cost is `O(depth)` per *materialized* row (capped at [`MAX_INDENT_GUIDES`]), never per tree.
fn indent_guides(
    folder_id: FolderId,
    depth: u32,
    theme: &PhoenixTheme,
) -> impl Iterator<Item = El> {
    let color = theme
        .text_tertiary
        .alpha(if theme.dark { 0.20 } else { 0.26 });
    (0..depth.min(MAX_INDENT_GUIDES)).map(move |level| {
        el().key(format!("folder-indent-{}-{level}", folder_id.0))
            .pin(Some(indent_guide_x(level)), Some(0.0), None, Some(0.0))
            .w(1.0)
            .fill(color)
    })
}

fn folder_row_el(descriptor: &VisibleFolderRow, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let folder_id = descriptor.folder_id;
    let active = state.active_folder == Some(folder_id);
    let indent = 6.0 + descriptor.depth as f32 * INDENT_STEP;
    let mut row_el = row()
        .key(format!("folder-row-{}", folder_id.0))
        .h(ROW_HEIGHT)
        .w_full()
        .pl(indent)
        .pr(18.0)
        .gap(5.0)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("treeitem")
        .label(descriptor.name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .on_key(|s: &mut DesktopState, ev: &KeyEvent, tx: &mut Tx| handle_tree_key(s, ev, tx))
        .on_any_press(|s: &mut DesktopState, _button, _press, _tx: &mut Tx| {
            crate::grid::note_folder_pointer_press(s);
        })
        .on_press(move |s: &mut DesktopState| {
            if crate::grid::folder_press_opens(s) {
                open_folder(s, folder_id);
            }
        })
        .on_double_press(move |s: &mut DesktopState| {
            if crate::grid::folder_double_press_opens(s) {
                // Folders open on the double click: that click opens, it does not also expand.
                open_folder(s, folder_id);
            } else if s.prefs.sidebar.folder_double_click == FolderDoubleClick::ToggleExpand {
                toggle_folder(s, folder_id);
            }
        })
        .on_payload_hover(
            move |s: &mut DesktopState, hover, _tx| match hover.phase() {
                PayloadHoverPhase::Leave => {
                    if s.folder_drop_hover == Some(folder_id) {
                        s.folder_drop_hover = None;
                    }
                }
                _ => s.folder_drop_hover = Some(folder_id),
            },
        )
        .on_payload_drop_as(
            move |s: &mut DesktopState, drag: &crate::grid::ItemDrag, _pt, _tx| {
                s.folder_drop_hover = None;
                let move_from = drag.source_folder.filter(|src| *src != folder_id);
                s.assign_items_to_folder(&drag.items, folder_id, move_from);
            },
        );
    row_el = row_active_state(row_el, active, theme);
    if state.folder_drop_hover == Some(folder_id) {
        row_el = row_el
            .fill(theme.accent.alpha(0.16))
            .border(1.5, theme.accent);
    }
    row_el = attach_folder_menu(row_el, folder_id);
    row_el = row_el.children(indent_guides(folder_id, descriptor.depth, theme));

    row_el = row_el
        .child(chevron_el(descriptor, theme))
        .child(folder_glyph_el(state, descriptor, active, theme));

    let show_count = state.prefs.sidebar.show_counts && !state.is_folder_locked(folder_id);
    let count = if show_count {
        format_count(descriptor.item_count)
    } else {
        String::new()
    };
    let travel = if active {
        let room = folder_label_room(state, descriptor.depth, &count);
        folder_marquee_travel(text_width(&descriptor.name, TYPE_BODY_MEDIUM), room)
    } else {
        0.0
    };
    row_el = row_el.child(
        folder_name_label(
            format!("folder-name-{}", folder_id.0),
            &descriptor.name,
            active,
            travel,
            theme,
        )
        .ml(1.0),
    );
    if show_count {
        row_el = row_el.child(
            text(count)
                .key(format!("folder-count-{}", folder_id.0))
                .font(TYPE_MICRO_TABULAR)
                .color(if descriptor.unseen_count > 0 {
                    theme.accent_ink(if active {
                        ui::composite_over(theme.selrow, theme.sidebar)
                    } else {
                        theme.sidebar
                    })
                } else if active {
                    theme.text_secondary
                } else {
                    theme.text_tertiary
                }),
        );
    }
    row_el
}

fn pinned_row_el(state: &DesktopState, folder: &Folder, scrolls: bool, theme: &PhoenixTheme) -> El {
    let folder_id = folder.id;
    let active = state.active_folder == Some(folder_id);
    let mut row_el = row()
        .key(format!("pinned-row-{}", folder_id.0))
        .h(ROW_HEIGHT)
        .w_full()
        .pl(8.0)
        // The count's right edge is the smart rows' (8 pt); only a scrolling list leaves room
        // for its scrollbar.
        .pr(pinned_row_pad_r(scrolls))
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .label(folder.name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .folder_open(move |s: &mut DesktopState| open_folder(s, folder_id));
    row_el = row_active_state(row_el, active, theme);
    attach_folder_menu(row_el, folder_id)
        .child(avatar_el(
            state,
            folder_id,
            active,
            format!("pinned-avatar-{}", folder_id.0),
            theme,
        ))
        .child(folder_name_label(
            format!("pinned-name-{}", folder_id.0),
            &folder.name,
            active,
            if active {
                folder_marquee_travel(
                    text_width(&folder.name, TYPE_BODY_MEDIUM),
                    pinned_label_room(state, &format_count(folder.item_count)),
                )
            } else {
                0.0
            },
            theme,
        ))
        .children(
            (state.prefs.sidebar.show_counts && !state.is_folder_locked(folder_id)).then(|| {
                text(format_count(folder.item_count))
                    .key(format!("pinned-count-{}", folder_id.0))
                    .font(TYPE_MICRO_TABULAR)
                    .color(if active {
                        theme.text_secondary
                    } else {
                        theme.text_tertiary
                    })
            }),
        )
}

fn folder_tree(rows: &Rc<Vec<VisibleFolderRow>>, theme: PhoenixTheme) -> El {
    let key_rows = rows.clone();
    let build_rows = rows.clone();
    col()
        .key("folder-tree")
        .w_full()
        .pb(TREE_END_PAD)
        .growth(GrowthSpec::default())
        .role("tree")
        .virtual_rows(
            rows.len(),
            ROW_HEIGHT,
            move |_: &DesktopState, i| format!("folder-row-{}", key_rows[i].folder_id.0).into(),
            move |s: &DesktopState, i| folder_row_el(&build_rows[i], s, &theme),
        )
}

/// Docked 34 pt status footer: its top hairline continues the window-wide bottom status line.
/// The left edge carries the library switcher (active library name, an amber lock while
/// Read-Only Mode is on); a running tagging job (or a library open error) reads in quiet micro
/// text beside it; the right edge carries the Read-Only lock, `Pair Suzaku Mobile` and Settings.
fn footer(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut row_el = row()
        .key("sidebar-footer")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .pl(6.0)
        .pr(10.0)
        .gap(5.0)
        .center_y()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(library_switcher_button(state, theme));
    if let Some(err) = state.library_open_error.clone() {
        row_el = row_el
            .child(icon(&assets::WARNING_CIRCLE, STATUS_ICON).color(theme.destructive))
            .child(
                text(err)
                    .key("sidebar-footer-error")
                    .font(TYPE_MICRO)
                    .color(theme.destructive)
                    .min_w(0.0)
                    .truncate()
                    .grow(1.0),
            );
    } else {
        // A running job reads on a line of its own above the footer (see [`activity_row`]): the
        // footer's room beside the switcher and three buttons only fits a few characters.
        row_el = row_el.child(el().key("sidebar-footer-spacer").grow(1.0));
    }
    row_el
        .child(read_only_button(state, theme))
        .child(pair_button(theme))
        .child(settings_button(state, theme))
}

/// The running job (auto-tagging), spinner and full text, on its own line above the footer so
/// it is never cut to "Tag…". Absent while idle or while the footer shows a library error.
fn activity_row(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    if state.library_open_error.is_some() {
        return None;
    }
    let status = state.tagging_status.clone()?;
    Some(
        row()
            .key("sidebar-activity")
            .w_full()
            .h(ACTIVITY_ROW_H)
            .px(BODY_PAD + 6.0)
            .gap(ui::GAP_ROW)
            .center_y()
            .child(icon(&assets::CIRCLE_NOTCH, STATUS_ICON).color(theme.text_secondary))
            .child(
                text(status)
                    .key("sidebar-footer-text")
                    .font(TYPE_MICRO)
                    .color(theme.text_secondary)
                    .min_w(0.0)
                    .truncate()
                    .grow(1.0),
            ),
    )
}

/// Amber used for the Read-Only lock (reads as "caution", never as an error).
fn lock_amber(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(251, 191, 36, 1.0)
    } else {
        rgba(180, 83, 9, 1.0)
    }
}

/// An outline padlock (open when `!locked`) at `size` points: the same line style as every
/// other icon of the footer.
fn lock_glyph(key: &'static str, color: Color, size: f32, locked: bool) -> El {
    icon(
        if locked {
            &assets::LOCK
        } else {
            &assets::LOCK_OPEN
        },
        size,
    )
    .key(key)
    .color(color)
}

/// Footer-left library switcher: the active library's name and a chevron, plus an amber lock
/// pill while Read-Only Mode is on. Opens [`library_switcher_popover`].
fn library_switcher_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let name = crate::state::display_library_name(&state.library_name).to_string();
    let open = state.library_switcher_open;
    let mut btn = row()
        .key("sidebar-library-switcher")
        .h(24.0)
        .pl(6.0)
        .pr(5.0)
        .gap(5.0)
        .center_y()
        .min_w(0.0)
        .max_w(132.0)
        .shrink()
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .role("button")
        .label(format!("Library: {name}. Switch library"))
        .help("Switch library · Read-Only Mode")
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.97)
        .fill(if open {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(theme.hover)
        .on_press(|s: &mut DesktopState| {
            s.library_switcher_open = !s.library_switcher_open;
        })
        .child(
            icon(&assets::FOLDER_SIMPLE, STATUS_ICON)
                .key("sidebar-library-switcher-icon")
                .color(theme.text_secondary),
        )
        .child(
            text(name)
                .key("sidebar-library-switcher-name")
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_primary)
                .min_w(0.0)
                .truncate()
                .shrink(),
        );
    if state.is_read_only() {
        btn = btn.child(
            row()
                .key("sidebar-library-readonly-pill")
                .h(16.0)
                .px(4.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .fill(lock_amber(theme).alpha(0.16))
                .border(1.0, lock_amber(theme).alpha(0.42))
                .child(lock_glyph(
                    "sidebar-library-readonly-lock",
                    lock_amber(theme),
                    10.0,
                    true,
                )),
        );
    }
    btn.child(icon(&assets::CARET_UP, 10.0).color(theme.text_tertiary))
}

/// Footer lock toggle for Read-Only Mode: amber and closed while on.
fn read_only_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let on = state.is_read_only();
    el().key("sidebar-readonly-toggle")
        .size(24.0, 24.0)
        .radius(5.0)
        .continuous_corners()
        .center()
        .role("switch")
        .label("Read-Only Mode")
        .help(if on {
            "Read-Only Mode is on — click to unlock edits"
        } else {
            "Lock the library (Read-Only Mode)"
        })
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .fill(if on {
            lock_amber(theme).alpha(0.14)
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(theme.hover)
        .on_press(|s: &mut DesktopState| s.toggle_read_only_mode())
        .child(lock_glyph(
            "sidebar-readonly-glyph",
            if on {
                lock_amber(theme)
            } else {
                theme.text_secondary
            },
            STATUS_ICON,
            on,
        ))
}

fn switcher_row(
    key: String,
    title: String,
    subtitle: Option<String>,
    checked: bool,
    theme: &PhoenixTheme,
) -> El {
    let mut texts = col().grow(1.0).min_w(0.0).gap(1.0).child(
        text(title)
            .font(if checked {
                TYPE_CONTROL_MEDIUM
            } else {
                TYPE_CONTROL
            })
            .color(theme.text_primary)
            .min_w(0.0)
            .truncate(),
    );
    if let Some(sub) = subtitle {
        texts = texts.child(
            text(sub)
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .min_w(0.0)
                .truncate(),
        );
    }
    row()
        .key(key)
        .w_full()
        .min_h(30.0)
        .px(8.0)
        .py(4.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .role("menuitem")
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .hover_fill(theme.hover)
        .child(el().size(14.0, 14.0).center().child(if checked {
            icon(&assets::CHECK, 12.0).color(theme.accent)
        } else {
            el()
        }))
        .child(texts)
}

fn switcher_section(key: &'static str, label: &'static str, theme: &PhoenixTheme) -> El {
    text(label)
        .key(key)
        .font(TYPE_MICRO_SEMIBOLD)
        .color(theme.text_tertiary)
        .px(8.0)
        .pt(4.0)
        .pb(2.0)
}

fn library_file_name(path: &str) -> String {
    let p = std::path::Path::new(path);
    p.file_stem()
        .or_else(|| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// Opens the OS picker for a Suzaku database (`.db` / `.sqlite`) and switches to it.
pub fn pick_library_file(state: &mut DesktopState, tx: &mut Tx) {
    state.library_switcher_open = false;
    let options = FileDialogOptions {
        title: "Open Suzaku Library".to_string(),
        filters: vec![(
            "Suzaku library".to_string(),
            vec!["db".to_string(), "sqlite".to_string()],
        )],
        ..FileDialogOptions::default()
    };
    tx.open_file(options, |s: &mut DesktopState, result, _tx| {
        if let Ok(Some(path)) = result {
            s.open_library_path(path);
        }
    });
}

/// Opens the OS folder picker for an Eagle `.library` and opens (or adopts) it.
pub fn pick_eagle_library(state: &mut DesktopState, tx: &mut Tx) {
    state.library_switcher_open = false;
    let options = FileDialogOptions {
        title: "Import from Eagle Library…".to_string(),
        ..FileDialogOptions::default()
    };
    tx.open_folder(options, |s: &mut DesktopState, result, _tx| {
        if let Ok(Some(path)) = result {
            s.adopt_eagle_library(path);
        }
    });
}

/// The footer switcher's anchored menu: the active library (checked), recent libraries (one
/// click switches), `Sync from Another App…` (imported libraries only), `Open Library…`,
/// `Import from Another App…` and the Read-Only Mode switch.
/// Mounted at the window root so the sidebar never clips it.
pub fn library_switcher_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let active = state.active_library_path();
    let active_s = active.as_ref().map(|p| p.to_string_lossy().to_string());
    let mut list = col()
        .key("library-switcher-popover")
        .role("menu")
        .w(272.0)
        .padding(6.0)
        .gap(1.0)
        .radius(10.0)
        .continuous_corners()
        .fill(theme.menu_surface())
        .backdrop_blur(22.0)
        .border(1.0, theme.border)
        .shadow(
            10.0,
            28.0,
            rgba(0, 0, 0, if theme.dark { 0.45 } else { 0.14 }),
        )
        .anchored_fit("sidebar-library-switcher", Side::Top, Align::Start, 6.0)
        .modal(true, |s: &mut DesktopState| s.library_switcher_open = false)
        .on_escape(|s: &mut DesktopState, _tx| s.library_switcher_open = false)
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .child(switcher_section(
            "library-switcher-heading",
            "LIBRARIES",
            theme,
        ))
        .child(switcher_row(
            "library-switcher-active".to_string(),
            crate::state::display_library_name(&state.library_name).to_string(),
            Some(
                active_s
                    .clone()
                    .unwrap_or_else(|| "Demo library (not saved)".to_string()),
            ),
            true,
            theme,
        ));
    let recents: Vec<String> = state
        .prefs
        .recent_libraries
        .iter()
        .filter(|p| Some(*p) != active_s.as_ref())
        .take(6)
        .cloned()
        .collect();
    for (i, path) in recents.into_iter().enumerate() {
        let target = path.clone();
        list = list.child(
            switcher_row(
                format!("library-switcher-recent-{i}"),
                library_file_name(&path),
                Some(path.clone()),
                false,
                theme,
            )
            .label(format!("Switch to {}", library_file_name(&path)))
            .on_press(move |s: &mut DesktopState| {
                s.library_switcher_open = false;
                s.open_library_path(std::path::PathBuf::from(&target));
            }),
        );
    }
    let action = |key: &'static str, label: &'static str, glyph: &'static rune::Icon| {
        row()
            .key(key)
            .w_full()
            .h(30.0)
            .px(8.0)
            .gap(ui::GAP_ROW)
            .center_y()
            .radius(ui::RADIUS_SMALL)
            .role("menuitem")
            .label(label)
            .focusable(true)
            .focus_ring(2.0, 1.0, theme.selection)
            .hover_fill(theme.hover)
            .child(icon(glyph, ui::ICON_INLINE).color(theme.text_secondary))
            .child(text(label).font(TYPE_CONTROL).color(theme.text_primary))
    };
    let on = state.is_read_only();
    let sync_eagle = state.has_adopted_eagle_library().then(|| {
        action(
            "library-switcher-sync-eagle",
            "Sync from Another App…",
            &assets::REFRESH,
        )
        .on_press(|s: &mut DesktopState| {
            s.library_switcher_open = false;
            s.open_dialog(crate::dialogs::Dialog::SyncSources);
        })
    });
    list.child(el().h(1.0).w_full().my(4.0).fill(theme.border))
        .children(sync_eagle)
        .child(
            action(
                "library-switcher-open",
                "Open Library…",
                &assets::FOLDER_OPEN,
            )
            .on_press(|s: &mut DesktopState, tx: &mut Tx| pick_library_file(s, tx)),
        )
        .child(
            action(
                "library-switcher-adopt",
                "Import from Another App…",
                &assets::IMPORT,
            )
            .on_press(|s: &mut DesktopState| {
                s.library_switcher_open = false;
                s.open_dialog(crate::dialogs::Dialog::ImportSources);
            }),
        )
        .child(el().h(1.0).w_full().my(4.0).fill(theme.border))
        .child(
            row()
                .key("library-switcher-readonly")
                .w_full()
                .h(32.0)
                .px(8.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .child(lock_glyph(
                    "library-switcher-readonly-glyph",
                    if on {
                        lock_amber(theme)
                    } else {
                        theme.text_secondary
                    },
                    14.0,
                    on,
                ))
                .child(
                    text("Read-Only Mode")
                        .font(TYPE_CONTROL)
                        .color(theme.text_primary)
                        .grow(1.0),
                )
                .child(crate::settings::toggle_switch(
                    "library-switcher-readonly-switch",
                    "Read-Only Mode",
                    on,
                    theme,
                    |s: &mut DesktopState| s.toggle_read_only_mode(),
                )),
        )
}

/// Library tools share the same quiet surface. Selection stays with the active row.
fn quick_actions_bar(state: &DesktopState, theme: &PhoenixTheme) -> El {
    // The badge counts running plugin jobs, else the plugins that have a runner panel.
    let (badge_count, badge_running) = crate::runner_ui::badge(state);
    let plugins_open = state.runner_popover_open || state.runner_panel.is_some();

    let import_btn = row()
        .key("sidebar-import")
        .h(30.0)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .label("Import files (Ctrl+I)")
        .help("Import files")
        .help_keys(["Ctrl", "I"])
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .on_press(|s: &mut DesktopState, tx: &mut Tx| {
            if !s.reject_if_read_only("import files") {
                s.begin_import(tx);
            }
        })
        .child(icon(&assets::IMPORT, ui::ICON_INLINE).color(theme.accent))
        .child(
            text("Import")
                .font(TYPE_CONTROL_MEDIUM)
                .color(theme.text_primary)
                .truncate(),
        );

    let mut plugins_btn = row()
        .key("sidebar-plugins")
        .h(30.0)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .label("Plugins")
        .help("Run a plugin (Autotagger, …)")
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .fill(if plugins_open {
            theme.selrow
        } else {
            theme.ctl
        })
        .hover_fill(theme.ctl_strong)
        .border(
            1.0,
            if plugins_open {
                theme.accent
            } else {
                theme.border
            },
        )
        .on_press(|s: &mut DesktopState| s.toggle_runner_popover())
        .child(
            icon(&assets::PUZZLE, ui::ICON_INLINE).color(if plugins_open {
                theme.accent
            } else {
                rgba(167, 139, 250, 1.0)
            }),
        )
        .child(
            text("Plugins")
                .font(TYPE_CONTROL_MEDIUM)
                .color(theme.text_primary)
                .truncate(),
        );
    if badge_count > 0 {
        plugins_btn = plugins_btn.child(
            row()
                .key("sidebar-plugins-badge")
                .h(16.0)
                .px(5.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .fill(if badge_running {
                    theme.accent_fill
                } else {
                    theme.surface_elevated
                })
                .border(
                    1.0,
                    if badge_running {
                        theme.accent
                    } else {
                        theme.border
                    },
                )
                .child(
                    text(badge_count.to_string())
                        .font(TYPE_MICRO_TABULAR)
                        .color(if badge_running {
                            Color::WHITE
                        } else {
                            theme.text_secondary
                        }),
                ),
        );
    }

    row()
        .key("sidebar-quick-actions")
        .w_full()
        .px(BODY_PAD)
        .pb(8.0)
        .gap(ui::GAP_INLINE)
        .equal_columns(2)
        .child(import_btn)
        .child(plugins_btn)
}

/// Footer button: Unified Settings modal (`Ctrl+,`).
fn settings_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    el().key("sidebar-settings")
        .size(24.0, 24.0)
        .radius(5.0)
        .continuous_corners()
        .center()
        .role("button")
        .label("Settings (Ctrl+,)")
        .help("Settings (Ctrl+,)")
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .fill(if state.settings_open {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(theme.hover)
        .on_press(|s: &mut DesktopState| {
            if s.settings_open {
                s.close_settings();
            } else {
                s.open_settings(crate::state::SettingsTab::General);
            }
        })
        .child(
            icon(&assets::SETTINGS_GEAR, STATUS_ICON)
                .key("sidebar-settings-glyph")
                .color(if state.settings_open {
                    theme.accent
                } else {
                    theme.text_secondary
                }),
        )
}

/// Footer button that fetches the daemon's pairing URI and opens the mobile pairing modal.
fn pair_button(theme: &PhoenixTheme) -> El {
    el().key("sidebar-pair")
        .size(24.0, 24.0)
        .radius(5.0)
        .continuous_corners()
        .center()
        .role("button")
        .label("Pair Suzaku Mobile")
        .help("Pair Suzaku Mobile")
        .press_scale(0.96)
        .hover_fill(theme.hover)
        .on_press(|s: &mut DesktopState| s.open_pairing_modal())
        .child(
            icon(&assets::MOBILE_PAIR, STATUS_ICON)
                .key("sidebar-pair-glyph")
                .color(theme.text_secondary),
        )
}

pub(crate) fn add_smart_folder(state: &mut DesktopState) {
    state.open_new_smart_folder_editor();
}

fn toggle_smart_folders_section(state: &mut DesktopState) {
    state.sidebar_smart_folders_collapsed = !state.sidebar_smart_folders_collapsed;
}

fn toggle_boards_section(state: &mut DesktopState) {
    state.board.sidebar_collapsed = !state.board.sidebar_collapsed;
}

pub(crate) fn add_board(state: &mut DesktopState) {
    let ids = state.selection_ids();
    state.open_create_board(ids);
}

fn toggle_tag_groups_section(state: &mut DesktopState) {
    state.sidebar_tag_groups_collapsed = !state.sidebar_tag_groups_collapsed;
}

pub(crate) fn add_tag_group(state: &mut DesktopState) {
    state.open_create_tag_group();
}

/// Drag payload for reparenting a tag in the sidebar tag tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagDrag(pub TagId);

/// One visible row in the sidebar's hierarchical tag tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleTagRow {
    pub tag_id: TagId,
    pub name: String,
    pub depth: u32,
    pub has_children: bool,
    pub expanded: bool,
    pub parent_id: Option<TagId>,
    pub item_count: u32,
    pub group_color: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct VisibleTagRowsCacheKey {
    state_ptr: usize,
    tag_tree_rev: u64,
    tag_counts_rev: u64,
    catalog_len: usize,
    parents_len: usize,
    groups_len: usize,
    expanded_len: usize,
    expanded_xor: u64,
    counts_len: usize,
}

impl VisibleTagRowsCacheKey {
    fn from_state(state: &DesktopState) -> Self {
        let mut expanded_xor = 0u64;
        for id in &state.sidebar_tags_expanded {
            // Mix each expanded id so toggling between same-sized sets invalidates.
            expanded_xor ^= u64::from(id.0).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
        Self {
            state_ptr: state as *const DesktopState as usize,
            tag_tree_rev: state.tag_tree_rev,
            tag_counts_rev: state.tag_counts_rev,
            catalog_len: state.tag_catalog.len(),
            parents_len: state.tag_parents.len(),
            groups_len: state.tag_groups.len(),
            expanded_len: state.sidebar_tags_expanded.len(),
            expanded_xor,
            counts_len: state.tag_recursive_counts.len(),
        }
    }
}

thread_local! {
    static VISIBLE_TAG_ROWS_CACHE: std::cell::RefCell<Option<(VisibleTagRowsCacheKey, Rc<Vec<VisibleTagRow>>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Returns the cached visible sidebar tag rows, rebuilding only when the tag catalog,
/// hierarchy, expanded set, or recursive counts actually changed.
fn cached_visible_tag_rows(state: &DesktopState) -> Rc<Vec<VisibleTagRow>> {
    let key = VisibleTagRowsCacheKey::from_state(state);
    VISIBLE_TAG_ROWS_CACHE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some((cached_key, rows)) = guard.as_ref()
            && *cached_key == key
        {
            return Rc::clone(rows);
        }
        let rows = Rc::new(flatten_visible_tag_rows(state));
        *guard = Some((key, Rc::clone(&rows)));
        rows
    })
}

/// Flattens the library's tag hierarchy into visible sidebar rows iteratively and cycle-safely.
pub fn flatten_visible_tag_rows(state: &DesktopState) -> Vec<VisibleTagRow> {
    if state.tag_catalog.is_empty() {
        return Vec::new();
    }
    let group_colors: HashMap<&str, &str> = state
        .tag_groups
        .iter()
        .map(|g| (g.name.as_str(), g.color_hex.as_str()))
        .collect();
    // Pre-fold tag names once so sorting never allocates inside comparators.
    let lower_names: HashMap<TagId, String> = state
        .tag_catalog
        .iter()
        .map(|(&id, info)| (id, info.name.to_lowercase()))
        .collect();
    crate::tree_walk::flatten_expanded_tree(
        state
            .tag_catalog
            .keys()
            .map(|&id| (id, state.tag_parents.get(&id).copied())),
        &state.sidebar_tags_expanded,
        |ids| {
            ids.sort_unstable_by(|a, b| {
                let na = lower_names.get(a).map_or("", String::as_str);
                let nb = lower_names.get(b).map_or("", String::as_str);
                na.cmp(nb).then_with(|| a.0.cmp(&b.0))
            });
        },
    )
    .into_iter()
    .filter_map(|node| {
        let info = state.tag_catalog.get(&node.id)?;
        let group_color = group_colors
            .get(info.group.as_str())
            .map(|c| (*c).to_string());
        let item_count = state
            .tag_recursive_counts
            .get(&node.id)
            .copied()
            .unwrap_or(0);
        Some(VisibleTagRow {
            tag_id: node.id,
            name: info.name.clone(),
            depth: node.depth,
            has_children: node.has_children,
            expanded: node.expanded,
            parent_id: node.parent_id,
            item_count,
            group_color,
        })
    })
    .collect()
}

fn toggle_tags_section(state: &mut DesktopState) {
    state.sidebar_tags_collapsed = !state.sidebar_tags_collapsed;
}

pub(crate) fn add_root_tag(state: &mut DesktopState) {
    state.open_create_tag(None);
}

fn tag_tree_sidebar_menu(writable: bool, has_parent: bool) -> PopupMenu {
    let mut menu = PopupMenu::new()
        .item(PopupItem::new(
            "filter_recursive",
            "Filter (Include Child Tags)",
        ))
        .item(PopupItem::new("filter_exact", "Filter Exact Tag Only"))
        .item(PopupItem::new(
            "exclude_recursive",
            "Exclude Tag (and Children)",
        ))
        .separator()
        .item(PopupItem::new("new_child", "New Child Tag…").enabled(writable))
        .item(PopupItem::new("reparent", "Move Under Tag…").enabled(writable));
    if has_parent {
        menu = menu.item(PopupItem::new("promote_root", "Move to Root Level").enabled(writable));
    }
    menu.separator()
        .item(PopupItem::new("rename", "Rename Tag…").enabled(writable))
        .item(PopupItem::new("merge", "Merge Into…").enabled(writable))
        .item(PopupItem::new("group", "Set Tag Group…").enabled(writable))
        .item(PopupItem::new("delete", "Delete Tag…").enabled(writable))
}

fn tag_is_active_filter(state: &DesktopState, tid: TagId) -> bool {
    state
        .filter
        .tags
        .iter()
        .any(|p| matches!(p, TagPredicate::Has(id) | TagPredicate::HasExact(id) if *id == tid))
}

fn tag_indent_guides(tag_id: TagId, depth: u32, theme: &PhoenixTheme) -> impl Iterator<Item = El> {
    let color = theme
        .text_tertiary
        .alpha(if theme.dark { 0.20 } else { 0.26 });
    (0..depth.min(MAX_INDENT_GUIDES)).map(move |level| {
        el().key(format!("tag-indent-{}-{level}", tag_id.0))
            .pin(Some(indent_guide_x(level)), Some(0.0), None, Some(0.0))
            .w(1.0)
            .fill(color)
    })
}

fn tag_chevron_el(descriptor: &VisibleTagRow, theme: &PhoenixTheme) -> El {
    let tid = descriptor.tag_id;
    let (hit_w, hit_h) = CHEVRON_HIT;
    let mut base = el()
        .key(format!("tag-tree-chevron-{}", tid.0))
        .size(hit_w, hit_h)
        .mx(-(hit_w - CHEVRON_COLUMN) * 0.5)
        .my(-(hit_h - SMART_FOLDER_ROW_H) * 0.5)
        .radius(4.0)
        .center();
    if descriptor.has_children {
        let glyph = if descriptor.expanded {
            &assets::CARET_DOWN
        } else {
            &assets::CARET_RIGHT
        };
        base = base
            .role("button")
            .label(if descriptor.expanded {
                format!("Collapse {}", descriptor.name)
            } else {
                format!("Expand {}", descriptor.name)
            })
            .hover_fill(theme.hover)
            .on_press(move |s: &mut DesktopState| s.toggle_sidebar_tag(tid))
            .child(icon(glyph, 11.0).color(theme.text_tertiary));
    }
    base
}

/// Whether dropping `dragged` onto `target` (`None` = root level) is a valid hierarchy move.
/// Rejects read-only mode, no-op drops onto the current parent, self-drops, and descendant drops.
fn can_drop_tag_onto(state: &DesktopState, dragged: TagId, target: Option<TagId>) -> bool {
    if state.is_read_only() {
        return false;
    }
    if state.tag_parents.get(&dragged).copied() == target {
        return false;
    }
    let Some(dest) = target else {
        return true;
    };
    if dest == dragged {
        return false;
    }
    let mut cur = state.tag_parents.get(&dest).copied();
    let mut seen = HashSet::from([dest]);
    while let Some(ancestor) = cur {
        if ancestor == dragged {
            return false;
        }
        if !seen.insert(ancestor) {
            break;
        }
        cur = state.tag_parents.get(&ancestor).copied();
    }
    true
}

/// Handles roving arrow-key navigation (`Up`/`Down`/`Home`/`End`, `Left`/`Right` collapse/expand)
/// when a sidebar folder tree row (`folder-row-<id>`) or tag tree row (`tag-tree-row-<id>`) has
/// keyboard focus. Returns `true` when the key was consumed.
pub(crate) fn handle_tree_key(state: &mut DesktopState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if state.lock.locked
        || state.library_preparing.is_some()
        || state.capturing_shortcut.is_some()
        || state.viewer_open
        || state.dialog.is_some()
        || state.modal_overlay_open()
        || state.smart_folder_editor_open
        || state.filter_popover_open
        || state.app_menu.open
        || state.sidebar_collapsed
    {
        return false;
    }
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.shift {
        return false;
    }
    let Some(focused) = tx.focused() else {
        return false;
    };
    if let Some(id_str) = focused.strip_prefix("folder-row-")
        && let Ok(raw_id) = id_str.parse::<u32>()
    {
        let fid = FolderId(raw_id);
        let rows = visible_folder_rows(state);
        let Some(pos) = rows.iter().position(|r| r.folder_id == fid) else {
            return false;
        };
        match &ev.key {
            Key::Down => {
                if let Some(next) = rows.get(pos + 1) {
                    tx.focus(format!("folder-row-{}", next.folder_id.0), true);
                }
                return true;
            }
            Key::Up => {
                if pos > 0
                    && let Some(prev) = rows.get(pos - 1)
                {
                    tx.focus(format!("folder-row-{}", prev.folder_id.0), true);
                }
                return true;
            }
            Key::Home => {
                if let Some(first) = rows.first() {
                    tx.focus(format!("folder-row-{}", first.folder_id.0), true);
                }
                return true;
            }
            Key::End => {
                if let Some(last) = rows.last() {
                    tx.focus(format!("folder-row-{}", last.folder_id.0), true);
                }
                return true;
            }
            Key::Right => {
                let row = &rows[pos];
                if row.has_children {
                    if !row.expanded {
                        toggle_folder(state, fid);
                    } else if let Some(child) = rows.get(pos + 1)
                        && child.depth > row.depth
                    {
                        tx.focus(format!("folder-row-{}", child.folder_id.0), true);
                    }
                }
                return true;
            }
            Key::Left => {
                let row = &rows[pos];
                if row.has_children && row.expanded {
                    toggle_folder(state, fid);
                } else if let Some(parent_id) = state.folder(fid).and_then(|f| f.parent_id)
                    && rows.iter().any(|r| r.folder_id == parent_id)
                {
                    tx.focus(format!("folder-row-{}", parent_id.0), true);
                }
                return true;
            }
            Key::Enter => {
                open_folder(state, fid);
                return true;
            }
            _ => return false,
        }
    }
    if let Some(id_str) = focused.strip_prefix("tag-tree-row-")
        && let Ok(raw_id) = id_str.parse::<u32>()
    {
        let tid = TagId(raw_id);
        let rows = cached_visible_tag_rows(state);
        let Some(pos) = rows.iter().position(|r| r.tag_id == tid) else {
            return false;
        };
        match &ev.key {
            Key::Down => {
                if let Some(next) = rows.get(pos + 1) {
                    tx.focus(format!("tag-tree-row-{}", next.tag_id.0), true);
                }
                return true;
            }
            Key::Up => {
                if pos > 0
                    && let Some(prev) = rows.get(pos - 1)
                {
                    tx.focus(format!("tag-tree-row-{}", prev.tag_id.0), true);
                }
                return true;
            }
            Key::Home => {
                if let Some(first) = rows.first() {
                    tx.focus(format!("tag-tree-row-{}", first.tag_id.0), true);
                }
                return true;
            }
            Key::End => {
                if let Some(last) = rows.last() {
                    tx.focus(format!("tag-tree-row-{}", last.tag_id.0), true);
                }
                return true;
            }
            Key::Right => {
                let row = &rows[pos];
                if row.has_children {
                    if !row.expanded {
                        state.sidebar_tags_expanded.insert(tid);
                        state.touch_tag_tree();
                    } else if let Some(child) = rows.get(pos + 1)
                        && child.depth > row.depth
                    {
                        tx.focus(format!("tag-tree-row-{}", child.tag_id.0), true);
                    }
                }
                return true;
            }
            Key::Left => {
                let row = &rows[pos];
                if row.has_children && row.expanded {
                    state.sidebar_tags_expanded.remove(&tid);
                    state.touch_tag_tree();
                } else if let Some(parent_id) = row.parent_id
                    && rows.iter().any(|r| r.tag_id == parent_id)
                {
                    tx.focus(format!("tag-tree-row-{}", parent_id.0), true);
                }
                return true;
            }
            Key::Enter => {
                state.apply_sidebar_tag_filter(tid, false);
                return true;
            }
            _ => return false,
        }
    }
    false
}

fn tag_tree_row(
    descriptor: &VisibleTagRow,
    state: &DesktopState,
    show_counts: bool,
    theme: &PhoenixTheme,
) -> El {
    let tid = descriptor.tag_id;
    let has_parent = descriptor.parent_id.is_some();
    let active = tag_is_active_filter(state, tid);
    let indent = 6.0 + descriptor.depth as f32 * INDENT_STEP;
    let tint = descriptor
        .group_color
        .as_deref()
        .map(crate::dialogs::hex_color)
        .unwrap_or(if active {
            theme.accent
        } else {
            theme.text_tertiary
        });
    let mut r = row()
        .key(format!("tag-tree-row-{}", tid.0))
        .h(SMART_FOLDER_ROW_H)
        .w_full()
        .pl(indent)
        .pr(14.0)
        .gap(5.0)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("treeitem")
        .label(descriptor.name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .on_key(|s: &mut DesktopState, ev: &KeyEvent, tx: &mut Tx| handle_tree_key(s, ev, tx))
        .on_press(move |s: &mut DesktopState| {
            s.apply_sidebar_tag_filter(tid, false);
        })
        .on_payload_hover(
            move |s: &mut DesktopState, hover, _tx| match hover.phase() {
                PayloadHoverPhase::Leave => {
                    if s.tag_drop_hover == Some(tid) {
                        s.tag_drop_hover = None;
                    }
                }
                _ => {
                    let valid = hover
                        .downcast_ref::<TagDrag>()
                        .is_some_and(|drag| can_drop_tag_onto(s, drag.0, Some(tid)));
                    if valid {
                        s.tag_drop_hover = Some(tid);
                    } else if s.tag_drop_hover == Some(tid) {
                        s.tag_drop_hover = None;
                    }
                }
            },
        )
        .on_payload_drop_as(move |s: &mut DesktopState, drag: &TagDrag, _pt, _tx| {
            s.tag_drop_hover = None;
            if can_drop_tag_onto(s, drag.0, Some(tid)) {
                s.reparent_tag_now(drag.0, Some(tid));
            }
        })
        .on_secondary_press(
            move |state: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
                let writable = !state.is_read_only();
                tx.popup_menu(
                    tag_tree_sidebar_menu(writable, has_parent),
                    press,
                    move |s: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| match picked {
                        Some("filter_recursive") => s.apply_sidebar_tag_filter(tid, false),
                        Some("filter_exact") => s.apply_sidebar_tag_filter(tid, true),
                        Some("exclude_recursive") => s.exclude_sidebar_tag_filter(tid, false),
                        Some("new_child") => s.open_create_tag(Some(tid)),
                        Some("reparent") => s.open_reparent_tag(tid),
                        Some("promote_root") => {
                            s.reparent_tag_now(tid, None);
                        }
                        Some("rename") if !s.reject_if_read_only("rename a tag") => {
                            s.open_dialog(Dialog::RenameTag(tid));
                        }
                        Some("merge") if !s.reject_if_read_only("merge tags") => {
                            s.open_dialog(Dialog::MergeTag(tid));
                        }
                        Some("group") if !s.reject_if_read_only("change a tag group") => {
                            s.open_dialog(Dialog::TagGroup(tid));
                        }
                        Some("delete") if !s.reject_if_read_only("delete a tag") => {
                            s.open_dialog(Dialog::DeleteTag(tid));
                        }
                        _ => {}
                    },
                );
            },
        );
    r = row_active_state(r, active, theme);
    if state.tag_drop_hover == Some(tid) {
        r = r.fill(theme.accent.alpha(0.16)).border(1.5, theme.accent);
    }
    let mut body = row()
        .key(format!("tag-tree-body-{}", tid.0))
        .h_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(5.0)
        .center_y()
        .on_press(move |s: &mut DesktopState| {
            s.apply_sidebar_tag_filter(tid, false);
        })
        .on_drag_payload(move |s: &DesktopState| {
            (!s.is_read_only()).then(|| DragPayload::new(TagDrag(tid)))
        })
        .drag_preview_label(descriptor.name.clone())
        .child(
            el().size(FOLDER_ICON, FOLDER_ICON)
                .center()
                .child(icon(&assets::TAG_ICON, 13.0).color(tint)),
        )
        .child(
            text(descriptor.name.clone())
                .key(format!("tag-tree-name-{}", tid.0))
                .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                .color(if active {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })
                .min_w(0.0)
                .truncate()
                .grow(1.0),
        );
    if show_counts && descriptor.item_count > 0 {
        body = body.child(
            text(format_count(descriptor.item_count))
                .key(format!("tag-tree-count-{}", tid.0))
                .font(TYPE_MICRO_TABULAR)
                .color(if active {
                    theme.text_secondary
                } else {
                    theme.text_tertiary
                }),
        );
    }
    r.children(tag_indent_guides(tid, descriptor.depth, theme))
        .child(tag_chevron_el(descriptor, theme))
        .child(body)
}

fn tag_group_sidebar_menu(writable: bool) -> PopupMenu {
    PopupMenu::new()
        .item(PopupItem::new("filter", "Show Items in This Group"))
        .separator()
        .item(PopupItem::new("rename", "Rename Group…").enabled(writable))
        .item(PopupItem::new("delete", "Delete Group…").enabled(writable))
}

fn tag_group_row(
    group: &TagGroup,
    active: bool,
    tag_count: Option<u32>,
    theme: &PhoenixTheme,
) -> El {
    let gid = group.id;
    let tint = crate::dialogs::hex_color(&group.color_hex);
    let r = row()
        .key(format!("tag-group-{}", gid.0))
        .h(SMART_FOLDER_ROW_H)
        .w_full()
        .px(8.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .label(group.name.clone())
        .focusable(true)
        .focus_ring(2.0, 1.0, theme.selection)
        .press_scale(0.96)
        .on_press(move |s: &mut DesktopState| s.apply_tag_group_filter(gid))
        .on_secondary_press(
            move |state: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
                let writable = !state.is_read_only();
                tx.popup_menu(
                    tag_group_sidebar_menu(writable),
                    press,
                    move |s: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| match picked {
                        Some("filter") => s.apply_tag_group_filter(gid),
                        Some("rename") => s.open_rename_tag_group(gid),
                        Some("delete") => s.open_delete_tag_group(gid),
                        _ => {}
                    },
                );
            },
        );
    let r = row_active_state(r, active, theme)
        .child(
            el().size(SMART_ICON, SMART_ICON)
                .center()
                .child(icon(&assets::TAG_ICON, FOLDER_ICON).color(tint)),
        )
        .child(
            text(group.name.clone())
                .key(format!("tag-group-name-{}", gid.0))
                .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                .color(if active {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })
                .truncate()
                .grow(1.0),
        );
    match tag_count {
        Some(n) => r.child(
            text(format_count(n))
                .key(format!("tag-group-count-{}", gid.0))
                .font(TYPE_MICRO_TABULAR)
                .color(if active {
                    theme.text_secondary
                } else {
                    theme.text_tertiary
                }),
        ),
        None => r,
    }
}

fn toggle_pinned_section(state: &mut DesktopState) {
    state.sidebar_pinned_collapsed = !state.sidebar_pinned_collapsed;
}

fn toggle_folders_section(state: &mut DesktopState) {
    state.sidebar_folders_collapsed = !state.sidebar_folders_collapsed;
}

pub(crate) fn add_top_level_folder(state: &mut DesktopState) {
    create_folder(state, None);
}

#[cfg(test)]
pub fn sidebar_view(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    let insets = cx.chrome_insets();
    sidebar_view_in_stage(
        state,
        theme,
        cx,
        state.sidebar_width,
        cx.window_size().1,
        DockHeader::new(insets.leading.max(0.0), 0.0),
    )
}

pub(crate) fn sidebar_view_in_stage(
    state: &DesktopState,
    theme: &PhoenixTheme,
    _cx: &mut Cx<DesktopState>,
    width: f32,
    height: f32,
    dock: DockHeader,
) -> El {
    let leading_inset = dock.leading;
    let trailing_inset = dock.trailing;
    if state.sidebar_collapsed {
        return collapsed_rail(theme, leading_inset);
    }

    let rows = visible_folder_rows(state);

    let pinned_ids = state.pinned_folder_ids();
    let pinned: Vec<&Folder> = pinned_ids
        .iter()
        .filter_map(|&id| state.folder(id))
        .collect();

    let active = active_collection(state);
    let sb = &state.prefs.sidebar;
    let counts = sb.show_counts;
    let c = move |n: Option<u32>| n.filter(|_| counts);

    // Everything above the folder tree: the smart rows, Smart Folders and Pinned. It scrolls
    // (and shrinks) when the window is too short for it plus the tree's minimum viewport, so
    // rows can never paint under the folder filter or the footer.
    let mut body = col()
        .key("sidebar-top-content")
        .w_full()
        .child(smart_row(
            "smart-all",
            state.tr("nav.all"),
            &assets::SQUARES_FOUR,
            c(Some(state.total_items)),
            active == Some(Collection::All),
            theme,
            open_all_items,
        ))
        .child(smart_row(
            "smart-recent",
            state.tr("nav.recent"),
            &assets::CLOCK_RECENT,
            c((state.recent_count > 0).then_some(state.recent_count)),
            active == Some(Collection::Recent),
            theme,
            open_recent,
        ))
        .child(smart_row(
            "smart-unsorted",
            state.tr("nav.unsorted"),
            &assets::TRAY,
            c((state.unsorted_count > 0).then_some(state.unsorted_count)),
            active == Some(Collection::Unsorted),
            theme,
            open_unsorted,
        ))
        .child(smart_row(
            "smart-favourites",
            state.tr("nav.favorites"),
            &assets::STAR_OUTLINE,
            c((state.favourites_count > 0).then_some(state.favourites_count)),
            active == Some(Collection::Favourites),
            theme,
            open_favourites,
        ))
        .child(sidebar_divider("sidebar-nav-divider", theme));
    if sb.show_tools {
        body = body
            .child(smart_row(
                "smart-tags",
                state.tr("nav.all_tags"),
                &assets::TAG_ICON,
                c(Some(state.tag_catalog.len() as u32)),
                active == Some(Collection::Tags),
                theme,
                open_tags_browser,
            ))
            .child(smart_row(
                "smart-untagged",
                state.tr("nav.untagged"),
                &assets::TAG_OFF,
                c(Some(state.untagged_count)),
                active == Some(Collection::Untagged),
                theme,
                open_untagged,
            ))
            .child(smart_row(
                "smart-duplicates",
                state.tr("nav.duplicates"),
                &assets::DUPLICATES,
                None,
                active == Some(Collection::Duplicates),
                theme,
                open_duplicates,
            ))
            .child(smart_row(
                "smart-random",
                state.tr("nav.random_folder"),
                &assets::SHUFFLE,
                None,
                active == Some(Collection::Random),
                theme,
                open_random_folder,
            ))
            .child(smart_row(
                "smart-random-image",
                state.tr("nav.random_image"),
                &assets::IMAGE_OUTLINE,
                None,
                false,
                theme,
                open_random_image,
            ));
    }
    body = body.child(smart_row(
        "smart-trash",
        state.tr("nav.trash"),
        &assets::TRASH,
        c(Some(state.trash_count)),
        active == Some(Collection::Trash),
        theme,
        open_trash,
    ));

    if sb.show_smart_folders {
        // Saved Smart Folders: collapsible section header with a trailing `+` that opens the editor.
        let header = section_header(
            "sidebar-smart-folders-label",
            state.tr("nav.smart_folders").to_string(),
            None,
            Some((
                state.sidebar_smart_folders_collapsed,
                toggle_smart_folders_section,
            )),
            Some((
                "sidebar-smart-folder-add",
                state.tr("nav.new_smart_folder"),
                add_smart_folder,
            )),
            theme,
        );
        // Eagle smart folders that have no row because nothing in them could be translated.
        let header = if state.smart_folder_skipped.is_empty() {
            header
        } else {
            header.help(format!(
                "Eagle Smart Folders not imported:\n{}",
                state.smart_folder_skipped.join("\n")
            ))
        };
        body = body.child(header);
        if !state.sidebar_smart_folders_collapsed && !state.smart_folders.is_empty() {
            body = body.child(col().key("smart-folders").w_full().children(
                state.smart_folders.iter().map(|preset| {
                    smart_folder_row(
                        preset,
                        state.active_smart_folder.as_deref() == Some(preset.id.as_str()),
                        c(state.smart_folder_counts.get(&preset.id).copied()),
                        state.smart_folder_notes.get(&preset.id).map(String::as_str),
                        theme,
                    )
                }),
            ));
        }
    }

    {
        let board_count = (!state.board.boards.is_empty())
            .then_some(u32::try_from(state.board.boards.len()).unwrap_or(u32::MAX));
        body = body.child(section_header(
            "sidebar-boards-label",
            "Boards".to_string(),
            c(board_count),
            Some((state.board.sidebar_collapsed, toggle_boards_section)),
            Some(("sidebar-board-add", "New Moodboard", add_board)),
            theme,
        ));
        if !state.board.sidebar_collapsed && !state.board.boards.is_empty() {
            body = body.child(col().key("sidebar-boards").w_full().children(
                state.board.boards.iter().map(|board| {
                    let active = state.active_view == ActiveView::Board
                        && state.board.active_board_id.as_deref() == Some(board.id.as_str());
                    board_row(state, board, active, sb.show_counts, theme)
                }),
            ));
        }
    }

    if sb.show_tools && !state.tag_groups.is_empty() {
        body = body.child(section_header(
            "sidebar-tag-groups-label",
            "Tag Groups".to_string(),
            c(Some(state.tag_groups.len() as u32)),
            Some((
                state.sidebar_tag_groups_collapsed,
                toggle_tag_groups_section,
            )),
            Some(("sidebar-tag-group-add", "New Tag Group", add_tag_group)),
            theme,
        ));
        if !state.sidebar_tag_groups_collapsed {
            body = body.child(col().key("sidebar-tag-groups").w_full().children(
                state.tag_groups.iter().map(|group| {
                    let n = state.tag_ids_in_group(group.id).len() as u32;
                    tag_group_row(
                        group,
                        state.active_tag_group == Some(group.id),
                        c(Some(n)),
                        theme,
                    )
                }),
            ));
        }
    }

    if sb.show_tools {
        let mut tags_header = section_header(
            "sidebar-tags-label",
            "Tags".to_string(),
            c((!state.tag_catalog.is_empty()).then_some(state.tag_catalog.len() as u32)),
            Some((state.sidebar_tags_collapsed, toggle_tags_section)),
            Some(("sidebar-tag-add", "New Tag", add_root_tag)),
            theme,
        )
        .on_payload_hover(|s: &mut DesktopState, hover, _tx| match hover.phase() {
            PayloadHoverPhase::Leave => s.tag_drop_root_hover = false,
            _ => {
                s.tag_drop_root_hover = hover
                    .downcast_ref::<TagDrag>()
                    .is_some_and(|drag| can_drop_tag_onto(s, drag.0, None));
            }
        })
        .on_payload_drop_as(|s: &mut DesktopState, drag: &TagDrag, _pt, _tx| {
            s.tag_drop_root_hover = false;
            if can_drop_tag_onto(s, drag.0, None) {
                s.reparent_tag_now(drag.0, None);
            }
        });
        if state.tag_drop_root_hover {
            tags_header = tags_header
                .fill(theme.accent.alpha(0.16))
                .border(1.5, theme.accent);
        }
        body = body.child(tags_header);
        if !state.sidebar_tags_collapsed && !state.tag_catalog.is_empty() {
            let tag_rows = cached_visible_tag_rows(state);
            if !tag_rows.is_empty() {
                let tags_sb = ScrollBarStyle::native(
                    theme.text_tertiary.alpha(0.50),
                    theme.text_secondary.alpha(0.82),
                )
                .inside();
                let tree_el = if tag_rows.len() <= 200 {
                    col()
                        .key("sidebar-tag-tree-scroll")
                        .w_full()
                        .max_h(TAGS_TREE_MAX_H)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .role("tree")
                        .children(
                            tag_rows
                                .iter()
                                .map(|row| tag_tree_row(row, state, counts, theme)),
                        )
                        .scroll_bar_styled(tags_sb)
                } else {
                    let key_rows = Rc::clone(&tag_rows);
                    let build_rows = Rc::clone(&tag_rows);
                    let row_theme = *theme;
                    col()
                        .key("sidebar-tag-tree-scroll")
                        .w_full()
                        .h(TAGS_TREE_MAX_H)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(
                            col()
                                .key("sidebar-tag-tree")
                                .w_full()
                                .growth(GrowthSpec::default())
                                .role("tree")
                                .virtual_rows(
                                    tag_rows.len(),
                                    SMART_FOLDER_ROW_H,
                                    move |_: &DesktopState, i| {
                                        format!("tag-tree-row-{}", key_rows[i].tag_id.0).into()
                                    },
                                    move |s: &DesktopState, i| {
                                        tag_tree_row(&build_rows[i], s, counts, &row_theme)
                                    },
                                ),
                        )
                        .scroll_bar_styled(tags_sb)
                };
                body = body.child(tree_el);
            }
        }
    }

    if !pinned.is_empty() && sb.show_pinned {
        body = body.child(section_header(
            "sidebar-pinned-label",
            state.tr("nav.pinned").to_string(),
            c(Some(pinned.len() as u32)),
            Some((state.sidebar_pinned_collapsed, toggle_pinned_section)),
            None,
            theme,
        ));
        if !state.sidebar_pinned_collapsed {
            // The list's always-visible scrollbar only takes room from the rows when it scrolls.
            let scrolls = pinned_scrolls(state);
            let pinned_sb = ScrollBarStyle::native(
                theme.text_tertiary.alpha(0.50),
                theme.text_secondary.alpha(0.82),
            )
            .inside()
            .always_visible();
            body = body.child(
                // Height-capped so a long pinned list scrolls within the section instead of
                // consuming the rail above the folder tree (which keeps a `TREE_MIN_H`
                // viewport below).
                col()
                    .key("pinned-scroll")
                    .w_full()
                    .max_h(PINNED_MAX_H)
                    .scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .children(
                        pinned
                            .iter()
                            .map(|f| pinned_row_el(state, f, scrolls, theme)),
                    )
                    .scroll_bar_styled(pinned_sb),
            );
        }
    }

    let tree_sb = ScrollBarStyle::native(
        theme.text_tertiary.alpha(0.55),
        theme.text_secondary.alpha(0.88),
    )
    .inside()
    .always_visible();
    let top_sb = ScrollBarStyle::native(
        theme.text_tertiary.alpha(0.45),
        theme.text_secondary.alpha(0.82),
    )
    .inside();
    let top_overflows = state.sidebar_top_viewport_h.get() > 0.0
        && state.sidebar_top_content_h.get() > state.sidebar_top_viewport_h.get() + 1.0;
    let top = col()
        .key("sidebar-top-scroll")
        .w_full()
        .min_h(0.0)
        .shrink()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_layout_tx(|s: &mut DesktopState, rect: [f32; 4], tx: &mut Tx| {
            let was = s.sidebar_top_viewport_h.get() > 0.0
                && s.sidebar_top_content_h.get() > s.sidebar_top_viewport_h.get() + 1.0;
            s.sidebar_top_viewport_h.set(rect[3]);
            let now = rect[3] > 0.0 && s.sidebar_top_content_h.get() > rect[3] + 1.0;
            if was != now {
                tx.wake_after(std::time::Duration::ZERO);
            } else {
                tx.live_only();
            }
        })
        // Only reserve fade clearance when the top section actually overflows on short windows;
        // otherwise avoid an unnecessary empty gap above the Folders divider.
        .child(
            col()
                .key("sidebar-top-pad")
                .w_full()
                .shrink_by(0.0)
                .pb(if top_overflows { TOP_FADE_H } else { 0.0 })
                .child(body.shrink_by(0.0).on_layout_tx(
                    |s: &mut DesktopState, rect: [f32; 4], tx: &mut Tx| {
                        let was = s.sidebar_top_viewport_h.get() > 0.0
                            && s.sidebar_top_content_h.get() > s.sidebar_top_viewport_h.get() + 1.0;
                        s.sidebar_top_content_h.set(rect[3]);
                        let now = s.sidebar_top_viewport_h.get() > 0.0
                            && rect[3] > s.sidebar_top_viewport_h.get() + 1.0;
                        if was != now {
                            tx.wake_after(std::time::Duration::ZERO);
                        } else {
                            tx.live_only();
                        }
                    },
                )),
        )
        .scroll_bar_styled(top_sb);
    // Where the top section is cut by the Folders header (a short window), the rows fade out
    // instead of being sliced mid-line.
    let mut top_wrap = col()
        .key("sidebar-top-wrap")
        .w_full()
        .min_h(0.0)
        .shrink()
        .child(top);
    if top_overflows {
        top_wrap = top_wrap.child(
            el().key("sidebar-top-fade")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(TOP_FADE_H)
                .linear_gradient(
                    PI,
                    [
                        (0.0, theme.sidebar.alpha(0.0)),
                        (0.55, theme.sidebar.alpha(0.88)),
                        (1.0, theme.sidebar),
                    ],
                ),
        );
    }
    let top = top_wrap;
    // Padded, vertically growing body: every row's hover pill insets `8` from the pane edge
    // and the tree scrolls in the space left above the bottom filter and the docked footer.
    let body = col()
        .key("sidebar-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(BODY_PAD)
        .child(top)
        .child(section_header(
            "sidebar-folders-label",
            state.tr("nav.folders").to_string(),
            c(Some(state.folders.len() as u32)),
            Some((state.sidebar_folders_collapsed, toggle_folders_section)),
            Some((
                "sidebar-folder-add",
                state.tr("nav.new_folder"),
                add_top_level_folder,
            )),
            theme,
        ))
        .children((!state.sidebar_folders_collapsed).then(|| {
            // The tree viewport gets a native draggable scrollbar (so 54k+ folders can be
            // scrubbed 1:1!) and a 20 pt bottom fade into the filter input.
            col()
                .key("folder-tree-wrap")
                .w_full()
                .grow(1.0)
                .shrink_by(0.0)
                .min_h(if height < 420.0 { 72.0 } else { TREE_MIN_H })
                .child(
                    col()
                        .key("folder-tree-scroll")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(folder_tree(&rows, *theme))
                        .scroll_bar_styled(tree_sb),
                )
                .child(
                    // Non-interactive: no press/hover handler, so clicks land on the rows
                    // underneath the fade.
                    el().key("folder-tree-fade")
                        .pin(Some(0.0), None, Some(0.0), Some(0.0))
                        .h(20.0)
                        .linear_gradient(
                            PI,
                            [(0.0, theme.sidebar.alpha(0.0)), (1.0, theme.sidebar)],
                        ),
                )
        }));

    let mut pane = col()
        .key("sidebar")
        .w(width)
        .h_full()
        .min_h(0.0)
        .fill(theme.sidebar)
        // Crisp 1 px split-pane divider between the rail and the main pane.
        .border_sides([0.0, 1.0, 0.0, 0.0], theme.border)
        .child(brand_row(state, theme, dock));
    if trailing_inset > 0.0 {
        // When docked on the rightmost edge under OS caption buttons, place dock & collapse
        // controls flush right on a slim sub-bar right beneath the titlebar band.
        pane = pane.child(
            row()
                .key("sidebar-caption-controls")
                .w_full()
                .h(30.0)
                .px(10.0)
                .gap(4.0)
                .center_y()
                .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
                .child(el().grow(1.0))
                .child(dock.move_button(DockPanel::Library, theme))
                .child(sidebar_collapse_button(theme)),
        );
    }
    pane.child(
        col()
            .key("sidebar-find-wrap")
            .w_full()
            .px(BODY_PAD)
            .pt(8.0)
            .pb(6.0)
            .child(find_row(state, theme)),
    )
    .child(quick_actions_bar(state, theme))
    .child(body)
    .child(folder_filter_bar(state, theme))
    .children(activity_row(state, theme))
    .child(footer(state, theme))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{ElementInfo, Env, Runtime};

    fn folder(id: u32, parent: Option<u32>, name: &str, item_count: u32, unseen: u32) -> Folder {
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
            unseen_count: unseen,
            item_count,
            eagle_extra_json: None,
        }
    }

    fn names(rows: &[VisibleFolderRow]) -> Vec<&str> {
        rows.iter().map(|r| r.name.as_str()).collect()
    }

    fn depths(rows: &[VisibleFolderRow]) -> Vec<u32> {
        rows.iter().map(|r| r.depth).collect()
    }

    #[test]
    fn collapses_branches_to_their_own_row() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 12),
            folder(2, Some(1), "maid cat", 66, 3),
            folder(3, Some(1), "school uniform", 41, 0),
            folder(4, None, "Artists", 133, 5),
        ];
        let rows = flatten_visible_folder_rows(&folders, &HashSet::new(), "");
        assert_eq!(names(&rows), ["Artists", "Cosplay"]);
        assert_eq!(depths(&rows), [0, 0]);
        assert_eq!(rows[1].item_count, 609);
        assert_eq!(rows[1].unseen_count, 12);
        assert!(rows[1].has_children && !rows[1].expanded);
    }

    #[test]
    fn expands_nested_branches_to_depth() {
        let folders = vec![
            folder(1, None, "Root", 0, 0),
            folder(2, Some(1), "Middle", 0, 0),
            folder(3, Some(2), "Leaf", 5, 1),
            folder(4, Some(1), "Sibling", 2, 0),
        ];
        let mut expanded = HashSet::new();
        expanded.insert(FolderId(1));
        expanded.insert(FolderId(2));
        let rows = flatten_visible_folder_rows(&folders, &expanded, "");
        assert_eq!(names(&rows), ["Root", "Middle", "Leaf", "Sibling"]);
        assert_eq!(depths(&rows), [0, 1, 2, 1]);
        assert!(rows[0].expanded && rows[2].depth == 2 && !rows[2].has_children);

        // Collapsing the middle branch hides the leaf again.
        let mut collapsed = HashSet::new();
        collapsed.insert(FolderId(1));
        let rows = flatten_visible_folder_rows(&folders, &collapsed, "");
        assert_eq!(names(&rows), ["Root", "Middle", "Sibling"]);
        assert_eq!(depths(&rows), [0, 1, 1]);
    }

    #[test]
    fn jump_filter_reveals_matches_and_context_ancestors() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 12),
            folder(2, Some(1), "maid cat", 66, 3),
            folder(3, Some(1), "school uniform", 41, 0),
            folder(4, None, "Artists", 133, 5),
        ];
        // Unrelated folders and collapsed state are ignored while typing.
        let mut expanded = HashSet::new();
        expanded.insert(FolderId(1));
        let rows = flatten_visible_folder_rows(&folders, &expanded, "cat");
        assert_eq!(names(&rows), ["Cosplay", "maid cat"]);
        assert_eq!(depths(&rows), [0, 1]);
        assert!(rows[0].expanded);
        assert_eq!(rows[1].unseen_count, 3);
    }

    #[test]
    fn jump_filter_is_case_insensitive_and_trims() {
        let folders = vec![
            folder(1, None, "KIMONO", 10, 2),
            folder(2, None, "beach", 3, 0),
        ];
        let rows = flatten_visible_folder_rows(&folders, &HashSet::new(), "  kiMONo ");
        assert_eq!(names(&rows), ["KIMONO"]);
    }

    #[test]
    fn fifty_thousand_folders_flatten_without_overflow() {
        // 50k flat folders, all collapsed: every folder materializes exactly one row.
        let folders: Vec<Folder> = (0..50_000)
            .map(|i| folder(i, None, &format!("archive{i:05}"), i, i % 7))
            .collect();
        let rows = flatten_visible_folder_rows(&folders, &HashSet::new(), "");
        assert_eq!(rows.len(), 50_000);
        assert!(rows.iter().all(|r| r.depth == 0 && !r.expanded));

        // A 50k-deep chain: filtering the deepest leaf must surface 50k context
        // ancestors without recursion.
        let mut chain: Vec<Folder> = (0..50_000)
            .map(|i| {
                let parent = if i > 0 { Some(i - 1) } else { None };
                folder(i, parent, &format!("level{i:05}"), 1, 0)
            })
            .collect();
        chain.last_mut().expect("chain non-empty").name = "needle-here".to_string();
        let rows = flatten_visible_folder_rows(&chain, &HashSet::new(), "needle");
        assert_eq!(rows.len(), 50_000);
        assert_eq!(rows.first().map(|r| r.depth), Some(0));
        assert_eq!(rows.last().map(|r| r.depth), Some(49_999));
        assert_eq!(rows.last().map(|r| r.name.as_str()), Some("needle-here"));
    }

    #[test]
    fn formats_counts_with_thousands_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(3_410), "3,410");
        assert_eq!(format_count(5_214), "5,214");
        assert_eq!(format_count(1_502_652), "1,502,652");
        assert_eq!(format_count(u32::MAX), "4,294,967,295");
    }

    fn sidebar_test_view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        sidebar_view(state, &PhoenixTheme::for_mode(state.dark), cx)
    }

    fn click_at(rt: &mut Runtime<DesktopState>, (x, y): (f32, f32)) {
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = center(rt, key);
        click_at(rt, (x, y));
    }

    fn center(rt: &Runtime<DesktopState>, key: &str) -> (f32, f32) {
        let rect = rt.presented(key).expect("element is presented").0;
        (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
    }

    fn element(rt: &Runtime<DesktopState>, key: &str) -> ElementInfo {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} is mounted"))
    }

    fn text_of(rt: &Runtime<DesktopState>, key: &str) -> String {
        element(rt, key)
            .text
            .unwrap_or_else(|| panic!("{key} is a text element"))
    }

    /// Whether `key` is mounted and not playing an exit transition (`presented` still
    /// reports exiting elements).
    fn live(rt: &Runtime<DesktopState>, key: &str) -> bool {
        rt.elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some(key) && !e.exiting)
    }

    fn runtime(folders: Vec<Folder>) -> Runtime<DesktopState> {
        let state = DesktopState {
            folders,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        rt
    }

    #[test]
    fn folder_rows_are_cached_and_invalidate_on_every_tree_change() {
        let mut state = DesktopState {
            folders: vec![
                folder(1, None, "Root", 3, 0),
                folder(2, Some(1), "Child", 2, 0),
                folder(3, None, "Other", 1, 0),
            ],
            ..DesktopState::default()
        };
        let first = visible_folder_rows(&state);
        assert_eq!(names(&first), ["Other", "Root"]);
        // Nothing changed: the same allocation comes back, nothing is re-flattened.
        assert!(Rc::ptr_eq(&first, &visible_folder_rows(&state)));

        // Expand, then collapse.
        state.toggle_folder_expanded(FolderId(1));
        let expanded = visible_folder_rows(&state);
        assert!(!Rc::ptr_eq(&first, &expanded));
        assert_eq!(names(&expanded), ["Other", "Root", "Child"]);
        assert!(Rc::ptr_eq(&expanded, &visible_folder_rows(&state)));
        state.toggle_folder_expanded(FolderId(1));
        assert_eq!(names(&visible_folder_rows(&state)), ["Other", "Root"]);

        // Pin flips a flag in place: the vector keeps its pointer and length.
        let before = visible_folder_rows(&state);
        assert!(!before[0].pinned);
        toggle_pinned(&mut state, FolderId(3));
        let after = visible_folder_rows(&state);
        assert!(!Rc::ptr_eq(&before, &after));
        assert!(after[0].pinned);

        // Create adds a row (and expands its parent).
        let created = create_folder(&mut state, Some(FolderId(1))).expect("folder created");
        let rows = visible_folder_rows(&state);
        assert!(rows.iter().any(|r| r.folder_id == created));

        // Typing a filter, in the bottom field or the jump finder, narrows the rows at once.
        state.folder_filter_query = "oth".to_string();
        assert_eq!(names(&visible_folder_rows(&state)), ["Other"]);
        state.folder_filter_query.clear();
        state.sidebar_jump = "child".to_string();
        let jumped = visible_folder_rows(&state);
        assert!(names(&jumped).contains(&"Child"));
        assert!(!names(&jumped).contains(&"Other"));
        state.sidebar_jump.clear();
        assert!(names(&visible_folder_rows(&state)).contains(&"Other"));

        // Replacing the folder list is caught without any revision bump.
        state.folders = vec![folder(9, None, "Solo", 1, 0)];
        assert_eq!(names(&visible_folder_rows(&state)), ["Solo"]);
    }

    fn insets_runtime(state: DesktopState, insets: rune::ChromeInsets) -> Runtime<DesktopState> {
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.set_chrome_insets(insets);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt
    }

    #[test]
    fn brand_row_clears_the_traffic_lights_and_drags_the_window() {
        let mut insets = rune::ChromeInsets::default();
        insets.leading = 78.0;
        insets.height = TOOLBAR_HEIGHT;
        let mut rt = insets_runtime(DesktopState::default(), insets);
        let badge = element(&rt, "sidebar-brand-icon").rect;
        assert!(
            badge[0] >= 78.0,
            "the brand icon starts at {}, under the traffic lights",
            badge[0]
        );

        let (x, y) = rt.find("sidebar-brand-name").expect("brand name");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        if cfg!(all(unix, not(target_os = "macos"))) {
            rt.pointer_move(x + 10.0, y);
        }
        assert_eq!(
            rt.take_titlebar_action(),
            Some(rune::TitlebarAction::Drag),
            "the brand row is part of the titlebar band"
        );
        rt.pointer_up(x, y);
        rt.frame(0.0);

        // The collapse control keeps its press.
        let (x, y) = rt.find("sidebar-collapse").expect("collapse control");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        assert_eq!(rt.take_titlebar_action(), None);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.sidebar_collapsed);
    }

    #[test]
    fn collapsed_rail_drags_the_window_and_keeps_its_control_clear_of_the_lights() {
        let state = DesktopState {
            sidebar_collapsed: true,
            ..DesktopState::default()
        };
        let mut insets = rune::ChromeInsets::default();
        insets.leading = 78.0;
        insets.height = TOOLBAR_HEIGHT;
        let mut rt = insets_runtime(state, insets);
        // The traffic lights are wider than the rail, so the control sits below the band.
        let control = element(&rt, "sidebar-collapse").rect;
        assert!(
            control[1] >= TOOLBAR_HEIGHT - 0.5,
            "the expand control sits at y {}, under the traffic lights",
            control[1]
        );
        let (x, y) = rt.find("sidebar-rail-top").expect("rail top cell");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        if cfg!(all(unix, not(target_os = "macos"))) {
            rt.pointer_move(x + 10.0, y);
        }
        assert_eq!(rt.take_titlebar_action(), Some(rune::TitlebarAction::Drag));
        rt.pointer_up(x, y);

        // Without window controls the control stays centred in the 42 pt top cell.
        let rt = insets_runtime(
            DesktopState {
                sidebar_collapsed: true,
                ..DesktopState::default()
            },
            rune::ChromeInsets::default(),
        );
        let control = element(&rt, "sidebar-collapse").rect;
        assert!(control[1] + control[3] <= TOOLBAR_HEIGHT);
    }

    #[test]
    fn rail_sits_directly_on_the_sidebar_token_without_a_surface_box() {
        let rt = runtime(Vec::new());
        let theme = PhoenixTheme::for_mode(true);

        let sidebar = element(&rt, "sidebar");
        assert_eq!(sidebar.fill, theme.sidebar);
        assert!((sidebar.rect[0]).abs() < 0.5 && (sidebar.rect[1]).abs() < 0.5);
        assert!((sidebar.rect[2] - SIDEBAR_WIDTH).abs() < 0.5);
        assert!((sidebar.rect[3] - 900.0).abs() < 0.5);
        assert!(
            rt.elements()
                .iter()
                .all(|e| e.key.as_deref() != Some("sidebar-surface"))
        );

        // The brand header is the docked 42 pt toolbar cell at the very top of the window,
        // carrying the real 22 pt red-and-orange app icon.
        let brand = element(&rt, "sidebar-brand").rect;
        assert!((brand[1]).abs() < 0.5, "brand starts at y=0: {}", brand[1]);
        assert!((brand[3] - TOOLBAR_HEIGHT).abs() < 0.5);
        let icon_rect = element(&rt, "sidebar-brand-icon").rect;
        assert!(
            (icon_rect[2] - 22.0).abs() < 0.5 && (icon_rect[3] - 22.0).abs() < 0.5,
            "brand icon must be 22x22, was {}x{}",
            icon_rect[2],
            icon_rect[3]
        );

        // The jump finder is a compact bordered control well on the canvas.
        let find = element(&rt, "sidebar-find");
        assert_eq!(find.fill, theme.ctl);
        assert!((find.rect[3] - FIND_HEIGHT).abs() < 0.5);

        assert_eq!(text_of(&rt, "sidebar-brand-name"), "Suzaku");
        let collapse = element(&rt, "sidebar-collapse").rect;
        assert!((collapse[2] - 28.0).abs() < 0.5 && (collapse[3] - 28.0).abs() < 0.5);
    }

    #[test]
    fn brand_header_shows_the_library_name() {
        let state = DesktopState {
            library_name: "Eagle.library".to_string(),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert_eq!(text_of(&rt, "sidebar-brand-name"), "Eagle.library");

        // An empty library name falls back to the Suzaku wordmark.
        let blank = DesktopState {
            library_name: String::new(),
            ..DesktopState::default()
        };
        let mut blank_rt = Runtime::new(
            blank,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        blank_rt.frame(0.0);
        assert_eq!(text_of(&blank_rt, "sidebar-brand-name"), "Suzaku");

        // The legacy default name is rebranded too, never shown as "Phoenix".
        let legacy = DesktopState {
            library_name: "Phoenix".to_string(),
            ..DesktopState::default()
        };
        let mut legacy_rt = Runtime::new(
            legacy,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        legacy_rt.frame(0.0);
        assert_eq!(text_of(&legacy_rt, "sidebar-brand-name"), "Suzaku");
    }

    #[test]
    fn collapsing_swaps_in_a_slim_rail_with_the_expand_button() {
        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 12)]);
        assert!(rt.presented("smart-all").is_some());

        click(&mut rt, "sidebar-collapse");
        assert!(rt.state.sidebar_collapsed);
        rt.frame(1.0 / 60.0);

        assert!(!live(&rt, "sidebar-brand"));
        assert!(!live(&rt, "sidebar-find"));
        let top = element(&rt, "sidebar-rail-top").rect;
        assert!((top[3] - TOOLBAR_HEIGHT).abs() < 0.5);

        click(&mut rt, "sidebar-collapse");
        assert!(!rt.state.sidebar_collapsed);
        rt.frame(1.0 / 60.0);
        assert!(live(&rt, "smart-all"));

        // In its own 38 pt column the rail fills exactly the collapsed width.
        let state = DesktopState {
            sidebar_collapsed: true,
            ..DesktopState::default()
        };
        let mut rail_rt = Runtime::new(
            state,
            sidebar_test_view,
            (COLLAPSED_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rail_rt.frame(0.0);
        let rail = element(&rail_rt, "sidebar");
        assert!((rail.rect[2] - COLLAPSED_WIDTH).abs() < 0.5);
        assert!((rail.rect[3] - 900.0).abs() < 0.5);
        assert_eq!(rail.fill, PhoenixTheme::for_mode(true).sidebar);
    }

    #[test]
    fn smart_collections_render_tabular_counts_and_click_into_state() {
        let folders = vec![folder(1, None, "Cosplay", 609, 12)];
        let state = DesktopState {
            folders,
            total_items: 1_502_652,
            recent_count: 3_410,
            unsorted_count: 12_077,
            favourites_count: 2_904,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        assert_eq!(text_of(&rt, "smart-all-count"), "1,502,652");
        assert_eq!(text_of(&rt, "smart-recent-count"), "3,410");
        assert_eq!(text_of(&rt, "smart-unsorted-count"), "12,077");
        assert_eq!(text_of(&rt, "smart-favourites-count"), "2,904");
        assert!(
            rt.elements()
                .iter()
                .all(|e| e.key.as_deref() != Some("smart-random-count")),
            "Random set has no count"
        );

        click(&mut rt, "smart-recent");
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert_eq!(rt.state.sort_key, SortKey::ModifiedAt);
        assert!(rt.state.active_folder.is_none());

        click(&mut rt, "smart-unsorted");
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert_eq!(rt.state.sort_key, SortKey::ManualFolderOrder);

        click(&mut rt, "smart-favourites");
        assert!(rt.state.filter.favourite_only);
        assert!(!rt.state.filter.unseen_only);

        // `Random folder` opens a real folder that has items, through the generic open path.
        click(&mut rt, "smart-random");
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));

        click(&mut rt, "smart-all");
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert_eq!(rt.state.sort_key, SortKey::CreatedAt);
        assert!(rt.state.active_folder.is_none());
        assert!(!rt.state.filter.favourite_only && !rt.state.filter.unseen_only);
    }

    #[test]
    fn optional_collection_counts_hide_at_zero() {
        let rt = runtime(Vec::new()); // all aggregate counts default to zero
        assert!(rt.presented("smart-recent-count").is_none());
        assert!(rt.presented("smart-unsorted-count").is_none());
        assert!(rt.presented("smart-favourites-count").is_none());
        assert_eq!(text_of(&rt, "smart-all-count"), "0");
        // Eagle's new views always carry a count, even at zero.
        assert_eq!(text_of(&rt, "smart-untagged-count"), "0");
        assert_eq!(text_of(&rt, "smart-tags-count"), "0");
        assert_eq!(text_of(&rt, "smart-trash-count"), "0");
    }

    #[test]
    fn eagle_smart_views_set_their_flags_and_clear_the_stale_ones() {
        let state = DesktopState {
            untagged_count: 41,
            trash_count: 7,
            tag_catalog: HashMap::from([(
                phoenix_core::TagId(1),
                crate::state::TagDisplayInfo {
                    name: "cat ears".to_string(),
                    group: "General".to_string(),
                },
            )]),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.state.viewport.first_row = 32;
        rt.frame(0.0);

        assert_eq!(text_of(&rt, "smart-untagged-count"), "41");
        assert_eq!(text_of(&rt, "smart-tags-count"), "1");
        assert_eq!(text_of(&rt, "smart-trash-count"), "7");

        click(&mut rt, "smart-untagged");
        assert!(rt.state.untagged_only);
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert!(rt.state.active_folder.is_none());
        assert_eq!(
            rt.state.viewport.first_row, 0,
            "a view switch scrolls back to the top"
        );

        click(&mut rt, "smart-trash");
        assert!(rt.state.trash_view);
        assert!(
            !rt.state.untagged_only,
            "Trash clears the stale untagged flag"
        );
        assert!(rt.state.active_folder.is_none());

        // `Unsorted` is a real query flag now, not just a sort key: Trash must clear it.
        click(&mut rt, "smart-unsorted");
        assert!(rt.state.unsorted_only);
        click(&mut rt, "smart-trash");
        assert!(
            !rt.state.unsorted_only,
            "Trash clears the stale unsorted flag"
        );
        assert!(rt.state.trash_view);

        click(&mut rt, "smart-tags");
        assert!(rt.state.tags_browser_open);
        assert!(!rt.state.trash_view, "All Tags clears the stale trash flag");

        click(&mut rt, "smart-recent");
        assert!(!rt.state.tags_browser_open);
        assert!(!rt.state.trash_view && !rt.state.untagged_only);
        assert_eq!(rt.state.sort_key, SortKey::ModifiedAt);

        click(&mut rt, "smart-all");
        assert!(!rt.state.tags_browser_open && !rt.state.trash_view && !rt.state.untagged_only);
        assert_eq!(rt.state.sort_key, SortKey::CreatedAt);
    }

    #[test]
    fn smart_folder_presets_render_and_apply_their_filter() {
        let mut rt = runtime(Vec::new());
        let presets = rt.state.smart_folders.clone();
        assert!(!presets.is_empty(), "default smart folders");
        // At least one preset must carry a kind and an orientation, otherwise the
        // assertions below would be vacuous against the bug they guard.
        assert!(
            presets
                .iter()
                .any(|p| !p.kinds.is_empty() && p.orientation.is_some()),
            "a preset exercises both the kind and the orientation filter"
        );

        for preset in &presets {
            let row_key = format!("smart-folder-{}", preset.id);
            assert!(rt.presented(&row_key).is_some(), "{row_key} renders");
            assert_eq!(
                text_of(&rt, &format!("smart-folder-name-{}", preset.id)),
                preset.name
            );

            click(&mut rt, &row_key);
            assert_eq!(
                rt.state.active_smart_folder.as_deref(),
                Some(preset.id.as_str())
            );
            assert_eq!(rt.state.active_view, ActiveView::AllItems);
            assert!(rt.state.active_folder.is_none());
            assert_eq!(rt.state.filter.min_rating, preset.min_rating);
            assert_eq!(rt.state.filter.kinds, preset.kinds);
            assert_eq!(rt.state.orientation_filter, preset.orientation);
        }
    }

    #[test]
    fn every_collection_clears_a_smart_folder_preset_filter() {
        let mut rt = runtime(Vec::new());
        let presets = rt.state.smart_folders.clone();

        // The preset's rating/kind/orientation filter is a query filter, not a collection
        // flag: every collection row must clear it, or `All` would silently show a grid
        // missing items while the preset row stops highlighting.
        for preset in &presets {
            let row_key = format!("smart-folder-{}", preset.id);
            for key in [
                "smart-all",
                "smart-recent",
                "smart-unsorted",
                "smart-favourites",
                "smart-random",
                "smart-untagged",
                "smart-tags",
                "smart-trash",
            ] {
                click(&mut rt, &row_key);
                assert_eq!(rt.state.filter.min_rating, preset.min_rating);
                assert_eq!(rt.state.filter.kinds, preset.kinds);
                assert_eq!(rt.state.orientation_filter, preset.orientation);

                click(&mut rt, key);
                assert!(
                    rt.state.active_smart_folder.is_none(),
                    "{key} clears the preset row"
                );
                assert_eq!(rt.state.filter.min_rating, None, "{key} clears the rating");
                assert!(
                    rt.state.filter.kinds.is_empty(),
                    "{key} clears the kind filter"
                );
                assert_eq!(
                    rt.state.orientation_filter, None,
                    "{key} clears the orientation"
                );
            }
        }
    }

    #[test]
    fn unsorted_highlights_from_its_flag_not_its_sort_key() {
        // A header sort change keeps the Unsorted query, so the flag must win.
        let mut state = DesktopState {
            unsorted_only: true,
            sort_key: SortKey::ModifiedAt,
            ..DesktopState::default()
        };
        assert_eq!(active_collection(&state), Some(Collection::Unsorted));

        // Plain manual-order sorting in `All` is not the Unsorted collection.
        state = DesktopState {
            active_view: ActiveView::AllItems,
            sort_key: SortKey::ManualFolderOrder,
            ..DesktopState::default()
        };
        assert_eq!(active_collection(&state), Some(Collection::All));

        // Flag precedence: Trash beats Untagged, Favourites beats a random sort.
        state = DesktopState {
            trash_view: true,
            untagged_only: true,
            ..DesktopState::default()
        };
        assert_eq!(active_collection(&state), Some(Collection::Trash));

        state = DesktopState {
            active_view: ActiveView::AllItems,
            filter: phoenix_core::Filter {
                favourite_only: true,
                ..phoenix_core::Filter::default()
            },
            sort_key: SortKey::Random(7),
            ..DesktopState::default()
        };
        assert_eq!(active_collection(&state), Some(Collection::Favourites));

        // A Smart Folder owns the highlight; no collection row may look selected.
        state = DesktopState {
            active_smart_folder: Some("top-rated".to_string()),
            sort_key: SortKey::Random(7),
            ..DesktopState::default()
        };
        assert_eq!(active_collection(&state), None);
    }

    #[test]
    fn clicking_a_folder_clears_a_smart_folder_preset_filter() {
        let folders = vec![folder(1, None, "Cosplay", 609, 12)];
        let mut rt = runtime(folders);
        // `portrait-shots` carries both a kind and an orientation.
        let preset = rt
            .state
            .smart_folders
            .iter()
            .find(|p| !p.kinds.is_empty() && p.orientation.is_some())
            .cloned()
            .expect("a preset with a kind and an orientation");
        click(&mut rt, &format!("smart-folder-{}", preset.id));
        assert_eq!(rt.state.filter.min_rating, preset.min_rating);
        assert_eq!(rt.state.filter.kinds, preset.kinds);
        assert_eq!(rt.state.orientation_filter, preset.orientation);

        click(&mut rt, "folder-row-1");
        assert!(rt.state.active_smart_folder.is_none());
        assert_eq!(rt.state.filter.min_rating, None);
        assert!(rt.state.filter.kinds.is_empty());
        assert_eq!(rt.state.orientation_filter, None);
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));
    }

    #[test]
    fn footer_pair_button_opens_the_mobile_pairing_modal() {
        let mut rt = runtime(Vec::new());
        let button = element(&rt, "sidebar-pair");
        assert!((button.rect[2] - 24.0).abs() < 0.5 && (button.rect[3] - 24.0).abs() < 0.5);
        assert_eq!(button.label.as_deref(), Some("Pair Suzaku Mobile"));
        assert!(!rt.state.pairing_modal_open);

        click(&mut rt, "sidebar-pair");
        assert!(rt.state.pairing_modal_open);
        // No user-facing "Eagle Plugins" or "Phoenix" text lives in the rail.
        for e in rt.elements() {
            for t in [e.text.as_deref(), e.label.as_deref()]
                .into_iter()
                .flatten()
            {
                assert!(
                    !t.contains("Eagle Plugins") && !t.contains("Phoenix"),
                    "stale branding in {:?}: {t}",
                    e.key
                );
            }
        }
    }

    #[test]
    fn folder_rows_indent_by_depth_and_show_counts_and_chevrons_at_every_depth() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 12),
            folder(2, Some(1), "mira tanaka", 138, 3),
            folder(3, Some(2), "maid cat", 66, 1),
            folder(4, Some(3), "behind the scenes", 12, 0),
        ];
        let expanded = HashSet::from([FolderId(1), FolderId(2), FolderId(3)]);
        let state = DesktopState {
            folders,
            sidebar_expanded: expanded,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        // Names share one gridline per depth: each level steps exactly `INDENT_STEP` right.
        let xs: Vec<f32> = (1u32..=4)
            .map(|id| element(&rt, &format!("folder-name-{id}")).rect[0])
            .collect();
        for pair in xs.windows(2) {
            assert!(
                (pair[1] - pair[0] - INDENT_STEP).abs() < 0.75,
                "label x steps by one indent: {xs:?}"
            );
        }

        // Folders with children carry a clickable caret at *every* depth; leaves keep the
        // empty 14 pt column so names stay aligned.
        for id in 1u32..=3 {
            let chevron = element(&rt, &format!("folder-chevron-{id}"));
            assert_eq!(chevron.role, "button", "folder {id} has a caret");
            // A generous 22×28 hit box centred on the 14 pt column the names indent by.
            assert!((chevron.rect[2] - 22.0).abs() < 0.5, "{:?}", chevron.rect);
            assert!((chevron.rect[3] - 28.0).abs() < 0.5, "{:?}", chevron.rect);
            let column_center = chevron.rect[0] + chevron.rect[2] * 0.5;
            let name_x = element(&rt, &format!("folder-name-{id}")).rect[0];
            assert!(
                (name_x - (column_center + CHEVRON_COLUMN * 0.5 + 5.0 + FOLDER_ICON + 5.0 + 1.0))
                    .abs()
                    < 0.75,
                "the wider hit box never pushes the name: {name_x} vs {:?}",
                chevron.rect
            );
        }
        assert_ne!(element(&rt, "folder-chevron-4").role, "button");

        // Every row shows the folder glyph and the recursive count, depth 0 through 3.
        for (id, count) in [(1u32, "609"), (2, "138"), (3, "66"), (4, "12")] {
            assert!(rt.presented(&format!("folder-glyph-{id}")).is_some());
            assert_eq!(text_of(&rt, &format!("folder-count-{id}")), count);
        }
        // No blank depth-1 avatar squares replace the caret.
        assert!(rt.presented("folder-avatar-2").is_none());
        // Indent guides (re-added after an earlier removal): one stroke per ancestor level,
        // centred on that ancestor's chevron column, spanning the whole row so the strokes of
        // adjacent rows join up.
        for (id, depth) in [(1u32, 0u32), (2, 1), (3, 2), (4, 3)] {
            let row_rect = element(&rt, &format!("folder-row-{id}")).rect;
            for level in 0..4u32 {
                let key = format!("folder-indent-{id}-{level}");
                if level >= depth {
                    assert!(rt.presented(&key).is_none(), "{key} must not exist");
                    continue;
                }
                let guide = element(&rt, &key).rect;
                let ancestor_id = level + 1;
                let chevron = element(&rt, &format!("folder-chevron-{ancestor_id}")).rect;
                let chevron_centre = chevron[0] + chevron[2] * 0.5;
                assert!(
                    (guide[0] + guide[2] * 0.5 - chevron_centre).abs() < 0.75,
                    "{key} sits on the ancestor chevron column: {guide:?} vs {chevron:?}"
                );
                assert!(
                    (guide[1] - row_rect[1]).abs() < 0.5 && (guide[3] - row_rect[3]).abs() < 0.5
                );
            }
        }
    }

    #[test]
    fn folder_counts_are_the_recursive_item_count_not_the_child_count() {
        use crate::state::FolderDisplayMeta;

        let folders = vec![
            folder(1, None, "Cosplay", 609, 0),
            folder(2, Some(1), "mira tanaka", 1_284, 0),
        ];
        let mut folder_meta = HashMap::new();
        folder_meta.insert(
            FolderId(2),
            FolderDisplayMeta {
                set_count: 138,
                child_count: 138,
                ..FolderDisplayMeta::default()
            },
        );
        let state = DesktopState {
            folders,
            sidebar_expanded: HashSet::from([FolderId(1)]),
            folder_meta,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert_eq!(text_of(&rt, "folder-count-2"), "1,284");
    }

    #[test]
    fn active_creator_and_set_rows_get_full_width_selection_fill() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 0),
            folder(2, Some(1), "mira tanaka", 1_284, 0),
            folder(3, Some(2), "maid cat", 66, 0),
        ];
        let expanded = HashSet::from([FolderId(1), FolderId(2)]);
        let state = DesktopState {
            folders,
            sidebar_expanded: expanded,
            active_folder: Some(FolderId(2)),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        let theme = PhoenixTheme::for_mode(true);
        let creator = element(&rt, "folder-row-2");
        assert_eq!(creator.fill, theme.selrow);
        assert!((creator.radius - 8.0).abs() < 0.01);
        assert!((creator.rect[2] - (SIDEBAR_WIDTH - 2.0 * BODY_PAD)).abs() < 0.5);
        assert_eq!(
            element(&rt, "folder-name-2")
                .text_style
                .expect("style")
                .weight,
            500.0
        );

        let set = element(&rt, "folder-row-3");
        assert_ne!(set.fill, theme.selrow);
    }

    #[test]
    fn sidebar_never_renders_unseen_badges() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 12),
            folder(2, Some(1), "maid cat", 66, 3),
        ];
        let expanded = HashSet::from([FolderId(1)]);
        let state = DesktopState {
            folders,
            sidebar_expanded: expanded,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        assert!(rt.elements().iter().all(|e| {
            !e.key
                .as_deref()
                .is_some_and(|k| k.starts_with("folder-unseen-"))
        }));
        assert!(
            rt.elements()
                .iter()
                .all(|e| e.fill != PhoenixTheme::for_mode(true).accent)
        );
    }

    #[test]
    fn folder_chevron_toggles_expansion_and_row_opens_the_folder() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 12),
            folder(2, Some(1), "maid cat", 66, 3),
        ];
        let mut rt = runtime(folders);

        // The tree renders the folder row; clicking the chevron expands it.
        click(&mut rt, "folder-chevron-1");
        assert!(rt.state.sidebar_expanded.contains(&FolderId(1)));

        rt.frame(1.0 / 60.0);
        assert!(rt.presented("folder-row-2").is_some());

        // Clicking a top-level row opens the generic folder view, never a forced sets grid.
        click(&mut rt, "folder-row-1");
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);

        click(&mut rt, "folder-chevron-1");
        assert!(!rt.state.sidebar_expanded.contains(&FolderId(1)));
    }

    #[test]
    fn sidebar_rows_open_on_a_double_click_when_the_setting_says_so() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 12),
            folder(2, Some(1), "maid cat", 66, 3),
        ];
        let mut rt = runtime(folders);
        rt.state.prefs.controls.open_folders = crate::prefs_ext::FolderOpenClick::DoubleClick;
        rt.invalidate();
        rt.frame(0.0);

        click(&mut rt, "folder-row-1");
        assert_ne!(
            rt.state.active_folder,
            Some(FolderId(1)),
            "one click leaves the folder closed"
        );
        rt.frame(1.0 / 60.0);
        click(&mut rt, "folder-row-1");
        assert_eq!(
            rt.state.active_folder,
            Some(FolderId(1)),
            "the double click opens it"
        );
    }

    #[test]
    fn pinned_rows_follow_the_open_folders_setting_too() {
        let mut pinned = folder(1, None, "Cosplay", 609, 0);
        pinned.pinned = true;
        let mut rt = runtime(vec![pinned]);
        rt.state.prefs.controls.open_folders = crate::prefs_ext::FolderOpenClick::DoubleClick;
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            rt.presented("pinned-row-1").is_some(),
            "the pinned section lists it"
        );
        click(&mut rt, "pinned-row-1");
        assert_ne!(
            rt.state.active_folder,
            Some(FolderId(1)),
            "one click leaves it closed"
        );
        rt.frame(1.0 / 60.0);
        click(&mut rt, "pinned-row-1");
        assert_eq!(
            rt.state.active_folder,
            Some(FolderId(1)),
            "the double click opens it"
        );
    }

    #[test]
    fn set_rows_open_the_set_detail() {
        let folders = vec![
            folder(1, None, "Cosplay", 609, 0),
            folder(2, Some(1), "mira tanaka", 1_284, 0),
            folder(3, Some(2), "maid cat", 66, 0),
        ];
        let expanded = HashSet::from([FolderId(1), FolderId(2)]);
        let state = DesktopState {
            folders,
            sidebar_expanded: expanded,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        click(&mut rt, "folder-row-3");
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        assert_eq!(rt.state.active_folder, Some(FolderId(3)));
    }

    #[test]
    fn finder_press_opens_the_palette_and_typing_drives_the_jump_filter() {
        use rune::{Key, KeyEvent, Mods};

        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 12)]);
        assert!(rt.presented("folder-row-1").is_some());
        assert!(!rt.state.command_palette_open);

        // An idle finder press hands off to the command palette.
        click(&mut rt, "sidebar-find");
        assert!(rt.state.command_palette_open);

        // Once focused, typing drives the tree's type-to-jump filter.
        rt.state.command_palette_open = false;
        for ch in "cosp".chars() {
            rt.key(KeyEvent {
                key: Key::Text(ch.to_string()),
                mods: Mods::default(),
            });
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.sidebar_jump, "cosp");
        assert!(rt.presented("folder-row-1").is_some());

        // Backspace trims, Escape clears.
        rt.key(KeyEvent {
            key: Key::Backspace,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.sidebar_jump, "cos");

        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.sidebar_jump.is_empty());

        // The finder's clear chip also clears without unfocusing.
        rt.key(KeyEvent {
            key: Key::Text("c".to_string()),
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.sidebar_jump, "c");
        click(&mut rt, "sidebar-find-clear");
        assert!(rt.state.sidebar_jump.is_empty());
    }

    #[test]
    fn pinned_section_is_height_capped_and_tree_keeps_a_viewport() {
        let folders: Vec<Folder> = (0..30)
            .map(|i| {
                let mut f = folder(i, None, &format!("pin{i:02}"), 10, 0);
                f.pinned = true;
                f
            })
            .collect();
        let rt = runtime(folders);

        let pinned_rect = rt.presented("pinned-scroll").expect("pins").0;
        assert!(
            pinned_rect[3] <= PINNED_MAX_H + 0.5,
            "pinned section must be capped, was {}",
            pinned_rect[3]
        );
        let tree_rect = rt.presented("folder-tree-scroll").expect("tree viewport").0;
        assert!(
            tree_rect[3] >= TREE_MIN_H - 0.5,
            "tree viewport must keep its minimum, was {}",
            tree_rect[3]
        );
        assert!(tree_rect[1] < 900.0);
        // The tree still renders its first folder.
        assert!(rt.presented("folder-row-0").is_some());
    }

    #[test]
    fn pinned_rows_show_avatar_name_and_tabular_count() {
        let mut f = folder(7, None, "momo lune", 176, 4);
        f.pinned = true;
        let mut rt = runtime(vec![f, folder(1, None, "Cosplay", 609, 12)]);

        assert!(rt.presented("pinned-avatar-7").is_some());
        assert_eq!(text_of(&rt, "pinned-name-7"), "momo lune");
        assert_eq!(text_of(&rt, "pinned-count-7"), "176");
        let avatar = element(&rt, "pinned-avatar-7").rect;
        assert!(
            (avatar[2] - PINNED_AVATAR).abs() < 0.5 && (avatar[3] - PINNED_AVATAR).abs() < 0.5,
            "the avatar fills the same icon column as the smart rows"
        );

        click(&mut rt, "pinned-row-7");
        assert_eq!(rt.state.active_folder, Some(FolderId(7)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
    }

    #[test]
    fn pinned_counts_end_where_the_smart_row_counts_end() {
        let mut f = folder(7, None, "momo lune", 176, 4);
        f.pinned = true;
        let rt = runtime(vec![f, folder(1, None, "Cosplay", 609, 12)]);
        let edge = |key: &str| {
            let [x, _, w, _] = element(&rt, key).rect;
            x + w
        };
        assert!(
            (edge("pinned-count-7") - edge("smart-all-count")).abs() < 0.5,
            "pinned {} vs smart {}",
            edge("pinned-count-7"),
            edge("smart-all-count")
        );
    }

    #[test]
    fn the_pinned_glyph_has_no_tile_and_the_folders_header_folds_its_tree() {
        let mut f = folder(7, None, "momo lune", 176, 4);
        f.pinned = true;
        let mut rt = runtime(vec![f, folder(1, None, "Cosplay", 609, 12)]);
        // The avatar box is the plain icon column (16 pt glyph, no filled 18 pt tile).
        assert!(rt.presented("pinned-avatar-7").is_some());
        // Folders is collapsible like Smart Folders and Pinned: a chevron, and the tree folds.
        assert!(rt.presented("sidebar-folders-label-chevron").is_some());
        assert!(rt.presented("folder-tree-scroll").is_some());
        click(&mut rt, "sidebar-folders-label-lead");
        assert!(rt.state.sidebar_folders_collapsed);
        assert!(!live(&rt, "folder-tree-scroll"), "the tree is folded away");
        assert!(
            rt.presented("sidebar-folders-label-text").is_some(),
            "the header stays"
        );
        click(&mut rt, "sidebar-folders-label-lead");
        assert!(live(&rt, "folder-tree-scroll"));
    }

    #[test]
    fn a_cut_off_top_section_fades_out_at_its_foot() {
        let mut f = folder(7, None, "momo lune", 176, 4);
        f.pinned = true;
        // Normal tall window: top section fits with no extra bottom fade margin.
        let rt_tall = runtime(vec![f.clone(), folder(1, None, "Cosplay", 609, 12)]);
        assert!(
            rt_tall.presented("sidebar-top-fade").is_none(),
            "non-overflowing top section must not reserve fade padding"
        );

        // Short window where the top section overflows: fade appears at the wrap's foot.
        let mut folders = vec![folder(1, None, "Cosplay", 609, 12)];
        for i in 0..6 {
            let mut p = folder(10 + i, None, &format!("pin-{i}"), 10, 1);
            p.pinned = true;
            folders.push(p);
        }
        let state = DesktopState {
            folders,
            sidebar_folders_collapsed: false,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 380.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        rt.invalidate();
        rt.frame(0.0);
        let wrap = element(&rt, "sidebar-top-wrap").rect;
        let fade = element(&rt, "sidebar-top-fade").rect;
        assert!(
            (fade[1] + fade[3] - (wrap[1] + wrap[3])).abs() < 0.5,
            "the fade sits at the wrap's foot"
        );
        assert!((fade[3] - TOP_FADE_H).abs() < 0.5);
    }

    #[test]
    fn section_rows_and_headers_share_one_icon_column_and_one_label_line() {
        let mut pinned = folder(7, None, "momo lune", 176, 4);
        pinned.pinned = true;
        let rt = runtime(vec![pinned, folder(1, None, "Cosplay", 609, 12)]);
        let x = |rt: &Runtime<DesktopState>, key: &str| element(rt, key).rect[0];
        // Icon column: smart rows, smart-folder rows (when any), pinned avatars.
        let icon_x = x(&rt, "smart-all-icon");
        assert!(
            (x(&rt, "pinned-avatar-7") - icon_x).abs() < 0.5,
            "pinned avatar on the icon column"
        );
        // Label line: smart rows, pinned names and every section header title.
        let label_x = |rt: &Runtime<DesktopState>, key: &str| {
            let e = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} is mounted"));
            e.rect[0]
        };
        let smart = element(&rt, "smart-all").rect;
        let smart_label = rt
            .elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some("All") && e.rect[0] > smart[0])
            .expect("label")
            .rect[0];
        for key in [
            "pinned-name-7",
            "sidebar-pinned-label-text",
            "sidebar-smart-folders-label-text",
            "sidebar-folders-label-text",
        ] {
            assert!(
                (label_x(&rt, key) - smart_label).abs() < 0.75,
                "{key} starts at {} but the smart rows' labels start at {smart_label}",
                label_x(&rt, key)
            );
        }
        // The chevrons of the toggling headers sit on the icon column too.
        let chev = element(&rt, "sidebar-pinned-label-chevron").rect;
        assert!(
            (chev[0] - icon_x).abs() < 0.75 && (chev[2] - SMART_ICON).abs() < 0.5,
            "header chevron column {chev:?} vs icon column x {icon_x}"
        );
    }

    #[test]
    fn the_status_footer_draws_every_glyph_at_one_size() {
        let (lib, dir) = crate::library::tests::seeded_library("footer-icons");
        let state = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        for key in [
            "sidebar-library-switcher-icon",
            "sidebar-readonly-glyph",
            "sidebar-pair-glyph",
            "sidebar-settings-glyph",
        ] {
            let glyph = element(&rt, key).rect;
            assert!(
                (glyph[2] - STATUS_ICON).abs() < 0.5 && (glyph[3] - STATUS_ICON).abs() < 0.5,
                "{key} is {glyph:?}, not {STATUS_ICON} pt square"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_running_job_reads_in_full_on_its_own_line_above_the_footer() {
        let state = DesktopState {
            tagging_status: Some("Tagging · 41k left".to_string()),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        let text = element(&rt, "sidebar-footer-text");
        let row = element(&rt, "sidebar-activity").rect;
        let footer = element(&rt, "sidebar-footer").rect;
        assert!(row[1] + row[3] <= footer[1] + 0.5, "above the footer");
        assert!(
            text.text_size.is_none_or(|[w, _]| w <= text.rect[2] + 0.5),
            "the whole status text fits its line, no ellipsis: {:?} in {:?}",
            text.text_size,
            text.rect
        );
    }

    #[test]
    fn brand_and_footer_render_their_design_rows() {
        let state = DesktopState {
            tagging_status: Some("Tagging · 41k left".to_string()),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        assert_eq!(text_of(&rt, "sidebar-brand-name"), "Suzaku");
        assert_eq!(text_of(&rt, "sidebar-footer-text"), "Tagging · 41k left");
        let footer = element(&rt, "sidebar-footer").rect;
        assert!((footer[3] - STATUS_BAR_HEIGHT).abs() < 0.5);
        // The footer is docked: it ends flush with the window's bottom edge.
        assert!((footer[1] + footer[3] - 900.0).abs() < 0.5);

        click(&mut rt, "sidebar-collapse");
        assert!(rt.state.sidebar_collapsed);
    }

    #[test]
    fn footer_shows_library_open_error_instead_of_status() {
        let state = DesktopState {
            tagging_status: Some("Tagging · 41k left".to_string()),
            library_open_error: Some("Demo only: library failed to open (locked)".to_string()),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        assert_eq!(
            text_of(&rt, "sidebar-footer-error"),
            "Demo only: library failed to open (locked)"
        );
        assert!(rt.presented("sidebar-footer-text").is_none());
        click(&mut rt, "sidebar-pair");
        assert!(rt.state.pairing_modal_open);
    }

    #[test]
    fn footer_is_silent_without_a_tagging_job() {
        let rt = runtime(Vec::new());
        assert!(rt.presented("sidebar-footer").is_some());
        assert!(rt.presented("sidebar-footer-text").is_none());
    }

    fn center_y_of(rt: &Runtime<DesktopState>, key: &str) -> f32 {
        let r = element(rt, key).rect;
        r[1] + r[3] * 0.5
    }

    fn type_text(rt: &mut Runtime<DesktopState>, text: &str) {
        use rune::{Key, KeyEvent, Mods};
        for ch in text.chars() {
            rt.key(KeyEvent {
                key: Key::Text(ch.to_string()),
                mods: Mods::default(),
            });
            rt.frame(1.0 / 60.0);
        }
    }

    /// A forest of `depth + 1` nested folders, each the only child of the previous one.
    fn chain(depth: u32) -> Vec<Folder> {
        (0..=depth)
            .map(|i| {
                let parent = if i > 0 { Some(i) } else { None };
                folder(i + 1, parent, &format!("level{i}"), 10 + i, 0)
            })
            .collect()
    }

    #[test]
    fn indent_guides_are_capped_and_only_exist_under_expanded_branches() {
        // A 30-deep chain, fully expanded: the deepest visible row never builds more than
        // `MAX_INDENT_GUIDES` strokes, and a collapsed branch contributes none at all.
        let folders = chain(30);
        let expanded: HashSet<FolderId> = folders.iter().map(|f| f.id).collect();
        let state = DesktopState {
            folders,
            sidebar_expanded: expanded,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 2000.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        let deepest = 31u32;
        let built = (0..31u32)
            .filter(|level| {
                rt.presented(&format!("folder-indent-{deepest}-{level}"))
                    .is_some()
            })
            .count();
        assert_eq!(
            built as u32, MAX_INDENT_GUIDES,
            "deep rows cap their guide count"
        );

        let folders = chain(3);
        let state = DesktopState {
            folders,
            sidebar_expanded: HashSet::new(),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("folder-row-1").is_some());
        assert!(
            rt.presented("folder-row-2").is_none(),
            "collapsed children are not built"
        );
        assert!(rt.presented("folder-indent-1-0").is_none());
    }

    #[test]
    fn clicking_a_folder_at_any_depth_opens_the_generic_folder_view() {
        // depth 0, 1, 2 and 10: none of them is ever forced into a sets grid or a set detail
        // by depth; every click lands on the same generic view.
        let folders = chain(10);
        let all: HashSet<FolderId> = folders.iter().map(|f| f.id).collect();
        let state = DesktopState {
            folders,
            sidebar_expanded: all,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 2000.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        for id in [1u32, 2, 3, 11] {
            click(&mut rt, &format!("folder-row-{id}"));
            assert_eq!(rt.state.active_folder, Some(FolderId(id)), "folder {id}");
            assert_eq!(rt.state.active_view, ActiveView::SetDetail, "folder {id}");
            assert!(rt.state.sidebar_expanded.contains(&FolderId(id)));
        }
        // The deepest folder is a leaf: no clickable caret.
        assert_ne!(element(&rt, "folder-chevron-11").role, "button");
    }

    #[test]
    fn deep_caret_toggles_without_opening_the_folder() {
        let folders = chain(4);
        let state = DesktopState {
            folders,
            sidebar_expanded: HashSet::from([FolderId(1), FolderId(2), FolderId(3)]),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("folder-row-4").is_some());

        // Collapse the depth-2 folder through its caret: its child disappears, nothing opens.
        click(&mut rt, "folder-chevron-3");
        assert!(!rt.state.sidebar_expanded.contains(&FolderId(3)));
        assert_eq!(rt.state.active_folder, None, "the caret never navigates");
        rt.frame(1.0 / 60.0);
        assert!(!live(&rt, "folder-row-4"));

        click(&mut rt, "folder-chevron-3");
        assert!(rt.state.sidebar_expanded.contains(&FolderId(3)));
        rt.frame(1.0 / 60.0);
        assert!(live(&rt, "folder-row-4"));
    }

    #[test]
    fn section_headers_show_the_total_folder_count_and_plus_buttons() {
        let mut rt = runtime(vec![
            folder(1, None, "Cosplay", 609, 0),
            folder(2, Some(1), "maid cat", 66, 0),
        ]);
        assert_eq!(text_of(&rt, "sidebar-folders-label-text"), "Folders");
        assert_eq!(text_of(&rt, "sidebar-folders-label-count"), "2");
        assert_eq!(
            text_of(&rt, "sidebar-smart-folders-label-text"),
            "Smart Folders"
        );

        // `+` next to Folders creates a top-level "New Folder" in memory (demo library).
        click(&mut rt, "sidebar-folder-add");
        assert_eq!(rt.state.folders.len(), 3);
        let created = rt.state.folders.last().expect("created").clone();
        assert_eq!(created.name, NEW_FOLDER_NAME);
        assert_eq!(created.parent_id, None);
        rt.frame(1.0 / 60.0);
        assert_eq!(text_of(&rt, "sidebar-folders-label-count"), "3");
        assert!(
            rt.presented(&format!("folder-row-{}", created.id.0))
                .is_some()
        );

        // `+` next to Smart Folders opens the editor, and clicking the header collapses it.
        assert!(!rt.state.smart_folder_editor_open);
        click(&mut rt, "sidebar-smart-folder-add");
        assert!(rt.state.smart_folder_editor_open);

        click(&mut rt, "sidebar-smart-folders-label-lead");
        assert!(rt.state.sidebar_smart_folders_collapsed);
        assert!(!live(&rt, "smart-folders"));
        click(&mut rt, "sidebar-smart-folders-label-lead");
        assert!(!rt.state.sidebar_smart_folders_collapsed);
        assert!(live(&rt, "smart-folders"));
    }

    #[test]
    fn active_smart_collection_and_smart_folder_get_selection_fill() {
        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 0)]);
        let theme = PhoenixTheme::for_mode(true);
        click(&mut rt, "smart-all");
        rt.frame(1.0);
        assert_eq!(element(&rt, "smart-all").fill, theme.selrow);
        assert_ne!(element(&rt, "smart-recent").fill, theme.selrow);

        let preset_id = rt.state.smart_folders[0].id.clone();
        let preset_key = format!("smart-folder-{preset_id}");
        click(&mut rt, &preset_key);
        rt.frame(1.0);
        assert_eq!(element(&rt, &preset_key).fill, theme.selrow);
        assert_ne!(element(&rt, "smart-all").fill, theme.selrow);
    }

    #[test]
    fn duplicates_row_opens_the_duplicate_finder_and_highlights() {
        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 0)]);
        click(&mut rt, "smart-duplicates");
        assert_eq!(rt.state.active_view, ActiveView::Duplicates);
        assert_eq!(active_collection(&rt.state), Some(Collection::Duplicates));
        assert_ne!(active_collection(&rt.state), Some(Collection::All));
        // Back to All: Duplicates stops highlighting.
        click(&mut rt, "smart-all");
        assert_eq!(rt.state.active_view, ActiveView::AllItems);
        assert_eq!(active_collection(&rt.state), Some(Collection::All));
    }

    #[test]
    fn smart_rows_use_larger_icons() {
        let rt = runtime(Vec::new());
        for key in ["smart-all", "smart-duplicates", "smart-trash"] {
            let row = element(&rt, key).rect;
            assert!(
                (row[3] - ROW_HEIGHT).abs() < 0.5,
                "{key} is {ROW_HEIGHT} pt tall"
            );
        }
    }

    #[test]
    fn bottom_filter_narrows_the_whole_tree_as_you_type() {
        let folders: Vec<Folder> = (0..400)
            .map(|i| folder(i + 1, None, &format!("archive{i:03}"), i, 0))
            .chain([folder(900, None, "needle", 5, 0)])
            .collect();
        let mut rt = runtime(folders);
        assert_eq!(text_of(&rt, "sidebar-folders-label-text"), "Folders");
        assert_eq!(text_of(&rt, "sidebar-folders-label-count"), "401");

        // The filter is pinned above the footer, 30 pt tall, with its clear button hidden.
        let filter = element(&rt, "sidebar-folder-filter").rect;
        let footer = element(&rt, "sidebar-footer").rect;
        assert!((filter[3] - FILTER_HEIGHT).abs() < 0.5);
        assert!(
            filter[1] + filter[3] < footer[1] + 0.5,
            "filter sits above the footer"
        );
        assert!(!live(&rt, "sidebar-folder-filter-clear"));

        click(&mut rt, "sidebar-folder-filter-input");
        type_text(&mut rt, "need");
        assert_eq!(rt.state.folder_filter_query, "need");
        assert!(rt.presented("folder-row-900").is_some());
        assert!(
            !live(&rt, "folder-row-1"),
            "non-matching folders leave the tree while filtering"
        );
        assert!(live(&rt, "sidebar-folder-filter-clear"));

        // The clear button empties both the query and the edit model and restores the tree.
        click(&mut rt, "sidebar-folder-filter-clear");
        assert!(rt.state.folder_filter_query.is_empty());
        assert!(rt.state.folder_filter_edit.text.is_empty());
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        // The full tree is back; the viewport stays anchored on the row that was matched, so
        // its unfiltered neighbours (not just the match) are on screen again.
        assert!(live(&rt, "folder-row-900"));
        assert!(live(&rt, "folder-row-400"), "unmatched rows are restored");
    }

    #[test]
    fn folder_filter_wins_over_the_jump_text_and_falls_back_to_it() {
        let mut state = DesktopState {
            folders: vec![
                folder(1, None, "alpha", 1, 0),
                folder(2, None, "beta", 1, 0),
            ],
            sidebar_jump: "alpha".to_string(),
            ..DesktopState::default()
        };
        assert_eq!(effective_filter(&state), "alpha");
        state.folder_filter_query = "  beta ".to_string();
        assert_eq!(effective_filter(&state), "beta");
        state.folder_filter_query.clear();
        state.sidebar_jump.clear();
        assert_eq!(effective_filter(&state), "");
    }

    #[test]
    fn filter_and_finder_text_sit_vertically_centred() {
        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 0)]);
        // Placeholder-state label of the top finder and the bottom filter input both centre on
        // their 28 / 32 pt rows (tight single-line TYPE_CONTROL, `center_y`).
        let find = center_y_of(&rt, "sidebar-find");
        let label = center_y_of(&rt, "sidebar-find-label");
        assert!(
            (find - label).abs() < 1.0,
            "finder label {label} vs row {find}"
        );

        let filter = center_y_of(&rt, "sidebar-folder-filter");
        let input = center_y_of(&rt, "sidebar-folder-filter-input");
        assert!(
            (filter - input).abs() < 1.0,
            "filter input {input} vs row {filter}"
        );

        // With text in it the field keeps its height and centre.
        click(&mut rt, "sidebar-folder-filter-input");
        type_text(&mut rt, "cos");
        let input = element(&rt, "sidebar-folder-filter-input").rect;
        assert!((input[1] + input[3] * 0.5 - filter).abs() < 1.0);
        let row = element(&rt, "sidebar-folder-filter").rect;
        assert!((row[3] - FILTER_HEIGHT).abs() < 0.5);
    }

    #[test]
    fn right_click_opens_the_folder_menu_on_tree_and_pinned_rows() {
        let mut pinned = folder(7, None, "momo lune", 176, 0);
        pinned.pinned = true;
        let mut rt = runtime(vec![pinned, folder(1, None, "Cosplay", 609, 0)]);

        let (x, y) = rt.find("folder-row-1").expect("tree row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let menu = rt.popup_menu().expect("menu queued on the tree row");
        for id in [
            "open",
            "pin",
            "subfolder",
            "rename",
            "move",
            "copy-name",
            "delete",
        ] {
            assert!(menu.find(id).is_some(), "{id} in {:?}", menu.entries());
        }
        assert_eq!(menu.find("open").expect("open").title(), "Open Folder");
        assert_eq!(menu.find("pin").expect("pin").title(), "Pin Folder");
        assert_eq!(
            menu.find("subfolder").expect("sub").title(),
            "New Subfolder"
        );
        assert_eq!(menu.find("copy-name").expect("copy").title(), "Copy Name");
        assert_eq!(menu.find("rename").expect("rename").title(), "Rename…");
        assert_eq!(menu.find("move").expect("move").title(), "Move to Folder…");
        assert_eq!(
            menu.find("delete").expect("delete").title(),
            "Delete Folder…"
        );

        // A pinned folder offers "Unpin Folder" from its pinned shortcut row.
        let mut rt2 = runtime({
            let mut f = folder(7, None, "momo lune", 176, 0);
            f.pinned = true;
            vec![f]
        });
        let (x, y) = rt2.find("pinned-row-7").expect("pinned row");
        rt2.secondary_down(x, y);
        rt2.secondary_up(x, y);
        rt2.frame(0.0);
        let menu = rt2.popup_menu().expect("menu queued on the pinned row");
        assert_eq!(menu.find("pin").expect("pin").title(), "Unpin Folder");
        let _ = rt;
    }

    #[test]
    fn pin_and_new_subfolder_actions_update_the_tree() {
        let mut state = DesktopState {
            folders: vec![folder(1, None, "Cosplay", 609, 0)],
            ..DesktopState::default()
        };
        toggle_pinned(&mut state, FolderId(1));
        assert!(state.folders[0].pinned);
        toggle_pinned(&mut state, FolderId(1));
        assert!(!state.folders[0].pinned);

        let id = create_folder(&mut state, Some(FolderId(1))).expect("created");
        assert_eq!(state.folders.len(), 2);
        let created = state.folders.iter().find(|f| f.id == id).expect("in state");
        assert_eq!(created.parent_id, Some(FolderId(1)));
        assert_eq!(created.name, NEW_FOLDER_NAME);
        assert!(
            state.sidebar_expanded.contains(&FolderId(1)),
            "the parent expands so the new subfolder is visible"
        );
        let rows = flatten_visible_folder_rows(&state.folders, &state.sidebar_expanded, "");
        assert_eq!(names(&rows), ["Cosplay", NEW_FOLDER_NAME]);
        assert_eq!(depths(&rows), [0, 1]);
    }

    #[test]
    fn random_folder_picks_a_real_folder_with_items_and_reveals_it() {
        let folders = vec![
            folder(1, None, "Empty", 0, 0),
            folder(2, Some(1), "Nested", 0, 0),
            folder(3, Some(2), "Deep with items", 42, 0),
        ];
        for seed in 0..8 {
            assert_eq!(pick_random_folder(&folders, None, seed), Some(FolderId(3)));
        }
        // Nothing but empty folders: no pick, so the caller shuffles the whole library.
        assert_eq!(pick_random_folder(&folders[..2], None, 1), None);

        let state = DesktopState {
            folders: folders.clone(),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        click(&mut rt, "smart-random");
        assert_eq!(rt.state.active_folder, Some(FolderId(3)));
        assert_eq!(rt.state.active_view, ActiveView::SetDetail);
        // The ancestors expanded, so the freshly opened deep row is visible in the tree.
        rt.frame(1.0 / 60.0);
        assert!(live(&rt, "folder-row-3"));

        // With no folder holding items it shuffles the library instead.
        let mut empty = runtime(vec![folder(1, None, "Empty", 0, 0)]);
        click(&mut empty, "smart-random");
        assert_eq!(empty.state.active_view, ActiveView::AllItems);
        assert!(matches!(empty.state.sort_key, SortKey::Random(_)));
        assert_eq!(active_collection(&empty.state), Some(Collection::Random));
    }

    #[test]
    fn random_image_opens_a_photo_in_the_viewer_and_never_a_video() {
        let mut state = crate::demo_state(true, ActiveView::AllItems);
        let photos: Vec<ItemId> = state
            .store
            .resident()
            .filter(|item| matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage))
            .map(|item| item.id)
            .collect();
        assert!(
            !photos.is_empty() && photos.len() < state.store.len(),
            "demo mixes kinds"
        );
        for _ in 0..6 {
            state.close_viewer();
            state.store.snapshot().ensure_lookup();
            open_random_image(&mut state);
            assert!(state.viewer_open, "the viewer opens");
            let open = state.selected_item.expect("an item is selected");
            assert!(photos.contains(&open), "{open:?} is a photo");
            assert!(state.pending_random_image.is_none());
        }
        // The Trash has nothing to pick from.
        state.close_viewer();
        state.trash_view = true;
        open_random_image(&mut state);
        assert!(!state.viewer_open);
        assert_eq!(
            state.status_toast.as_deref(),
            Some("No images in this library")
        );
    }

    #[test]
    fn the_sidebar_lists_random_image_right_after_random_folder() {
        let rt = runtime(Vec::new());
        let folder_row = element(&rt, "smart-random").rect;
        let image_row = element(&rt, "smart-random-image").rect;
        assert!(image_row[1] > folder_row[1] && image_row[1] - folder_row[1] < ROW_HEIGHT * 1.6);
    }

    #[test]
    fn the_random_pool_holds_distinct_folders_and_never_more_than_exist() {
        let all: Vec<FolderId> = (1..=40).map(FolderId).collect();
        for seed in 0..32 {
            let picked = pick_distinct(all.clone(), 6, seed);
            assert_eq!(picked.len(), 6, "seed {seed}");
            let distinct: HashSet<FolderId> = picked.iter().copied().collect();
            assert_eq!(distinct.len(), 6, "no folder twice");
        }
        // Fewer candidates than asked for: all of them, once, and no endless loop.
        assert_eq!(pick_distinct(vec![FolderId(7)], 6, 9), vec![FolderId(7)]);
        assert!(pick_distinct(Vec::new(), 6, 9).is_empty());
    }

    #[test]
    fn random_folder_opens_the_prewarmed_pool_first_and_never_the_open_folder() {
        let mut state = DesktopState {
            folders: vec![
                folder(1, None, "A", 5, 0),
                folder(2, None, "B", 5, 0),
                folder(3, None, "C", 0, 0),
            ],
            ..DesktopState::default()
        };
        // Pool order is the pick order; the open folder and an emptied folder are skipped.
        state.set_random_pool(vec![FolderId(1), FolderId(3), FolderId(2)]);
        state.active_folder = Some(FolderId(1));
        open_random_folder(&mut state);
        assert_eq!(state.active_folder, Some(FolderId(2)));
        assert_eq!(
            state.random_pool(),
            vec![FolderId(1)],
            "only the used entry and the empty one left the pool"
        );
        // The pool ran out of usable entries: a plain pick from the folder list still works.
        state.set_random_pool(vec![FolderId(2)]);
        open_random_folder(&mut state);
        assert_eq!(state.active_folder, Some(FolderId(1)));
    }

    #[test]
    fn random_folder_drops_the_filters_of_the_view_it_leaves() {
        let mut state = DesktopState {
            folders: vec![folder(1, None, "A", 5, 0), folder(2, None, "B", 5, 0)],
            ..DesktopState::default()
        };
        state.filter.favourite_only = true;
        state.filter.unseen_only = true;
        state
            .filter
            .tags
            .push(phoenix_core::TagPredicate::Has(phoenix_core::TagId(7)));
        state.untagged_only = true;
        state.active_smart_folder = Some("saved".into());
        state.set_random_pool(vec![FolderId(2)]);
        open_random_folder(&mut state);
        assert_eq!(state.active_folder, Some(FolderId(2)));
        assert!(!state.filter.favourite_only && !state.filter.unseen_only);
        assert!(
            state.filter.tags.is_empty(),
            "a leftover tag cannot hide the folder's items"
        );
        assert!(!state.untagged_only && state.active_smart_folder.is_none());
    }

    #[test]
    fn random_pick_avoids_the_open_folder_when_another_exists() {
        let folders = vec![folder(1, None, "A", 5, 0), folder(2, None, "B", 5, 0)];
        for seed in 0..16 {
            assert_eq!(
                pick_random_folder(&folders, Some(FolderId(1)), seed),
                Some(FolderId(2))
            );
        }
        // A lone candidate is still returned even when it is the open folder.
        assert_eq!(
            pick_random_folder(&folders[..1], Some(FolderId(1)), 3),
            Some(FolderId(1))
        );
    }

    #[test]
    fn cyclic_parent_ids_never_infinite_loop_in_expanded_or_filtered_flatten() {
        let root = folder(3, None, "Root", 1, 0);
        let a = folder(1, Some(3), "Alpha", 1, 0);
        let b = folder(2, Some(1), "Beta", 1, 0);
        let c = folder(4, Some(2), "Gamma", 1, 0);
        // Back-edge: folder 2 also appears as a child of 4, creating a cycle in `children`.
        let back = folder(2, Some(4), "BetaCycle", 1, 0);
        let d = folder(5, Some(4), "Delta", 1, 0);
        let folders = vec![root, a, b, c, back, d];
        let expanded: HashSet<FolderId> = [FolderId(1), FolderId(2), FolderId(3), FolderId(4)]
            .into_iter()
            .collect();
        let rows = flatten_visible_folder_rows(&folders, &expanded, "");
        assert!(rows.len() <= folders.len());
        let filtered = flatten_visible_folder_rows(&folders, &expanded, "delta");
        assert!(filtered.len() <= folders.len());
    }

    #[test]
    fn toggle_folder_does_not_invalidate_folder_data_revision() {
        let mut state = DesktopState {
            folders: vec![
                folder(1, None, "Parent", 2, 0),
                folder(2, Some(1), "Child", 2, 0),
            ],
            ..DesktopState::default()
        };
        let data_before = state.folder_data_revision;
        let rows_before = state.folder_tree_revision;
        toggle_folder(&mut state, FolderId(1));
        assert_eq!(state.folder_data_revision, data_before);
        assert_ne!(state.folder_tree_revision, rows_before);
    }

    // ── active indicator, footer, smart folder menu, folder colors ──────────────────────

    #[test]
    fn activating_a_row_never_shifts_its_icon_or_text() {
        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 0)]);
        rt.state.smart_folders = vec![SmartFolderPreset::new("s1", "Five stars")];
        rt.invalidate();
        rt.frame(0.0);
        let x_of = |rt: &Runtime<DesktopState>, key: &str| element(rt, key).rect[0];
        let recent_icon = x_of(&rt, "smart-recent-icon");
        let smart_name = x_of(&rt, "smart-folder-name-s1");
        click(&mut rt, "smart-recent");
        rt.frame(1.0);
        assert_eq!(active_collection(&rt.state), Some(Collection::Recent));
        assert!(
            (x_of(&rt, "smart-recent-icon") - recent_icon).abs() < 0.5,
            "the accent bar is out of flow: the icon stays put"
        );
        click(&mut rt, "smart-folder-s1");
        rt.frame(2.0);
        assert_eq!(rt.state.active_smart_folder.as_deref(), Some("s1"));
        assert!((x_of(&rt, "smart-folder-name-s1") - smart_name).abs() < 0.5);
        assert!((x_of(&rt, "smart-recent-icon") - recent_icon).abs() < 0.5);
    }

    #[test]
    fn smart_folder_and_pinned_rows_are_focusable() {
        let mut pinned = folder(7, None, "momo lune", 176, 0);
        pinned.pinned = true;
        let mut rt = runtime(vec![pinned]);
        rt.state.smart_folders = vec![SmartFolderPreset::new("s1", "Five stars")];
        rt.invalidate();
        rt.frame(0.0);
        assert!(element(&rt, "smart-folder-s1").focusable);
        assert!(element(&rt, "pinned-row-7").focusable);
    }

    #[test]
    fn an_idle_live_library_footer_is_quiet() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-footer");
        let state = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert!(
            rt.presented("sidebar-footer-text").is_none(),
            "no false Read-only status on a writable library"
        );
        assert!(rt.presented("sidebar-footer-spacer").is_some());
        assert!(
            !rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Read-only")),
            "no Read-only text anywhere"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn smart_state() -> DesktopState {
        DesktopState {
            smart_folders: vec![
                SmartFolderPreset {
                    min_rating: Some(5),
                    ..SmartFolderPreset::new("s1", "Five stars")
                },
                SmartFolderPreset::new("s2", "Videos"),
            ],
            ..DesktopState::default()
        }
    }

    #[test]
    fn smart_folder_rows_offer_update_and_delete() {
        let mut rt = Runtime::new(
            smart_state(),
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        let (x, y) = rt.find("smart-folder-s1").expect("smart folder row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let menu = rt.popup_menu().expect("smart folder menu");
        assert_eq!(menu.find("delete").unwrap().title(), "Delete Smart Folder");
        assert_eq!(
            menu.find("update").unwrap().title(),
            "Update from Current Filter"
        );

        // Update: the preset takes the current filter but keeps its id and name.
        rt.state.filter.min_rating = Some(2);
        rt.state.filter.favourite_only = true;
        rt.resolve_popup(Some("update")).expect("pick");
        rt.frame(1.0 / 60.0);
        let s1 = rt
            .state
            .smart_folders
            .iter()
            .find(|p| p.id == "s1")
            .unwrap();
        assert_eq!((s1.name.as_str(), s1.min_rating), ("Five stars", Some(2)));
        assert!(s1.favourites_only);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap()
                .contains("Updated")
        );

        // Delete through the menu: it only asks; nothing is deleted until confirmed.
        rt.state.active_smart_folder = Some("s1".to_string());
        let (x, y) = rt.find("smart-folder-s1").expect("smart folder row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(2.0 / 60.0);
        rt.resolve_popup(Some("delete")).expect("pick");
        rt.frame(3.0 / 60.0);
        assert_eq!(rt.state.dialog, Some(Dialog::DeleteSmartFolder));
        assert_eq!(rt.state.dialog_smart_folder.as_deref(), Some("s1"));
        assert_eq!(
            rt.state.smart_folders.len(),
            2,
            "not deleted before confirming"
        );
        assert!(live(&rt, "smart-folder-s1"));
        // Cancelling keeps it.
        rt.state.close_dialog();
        assert_eq!(rt.state.smart_folders.len(), 2);
        assert_eq!(rt.state.active_smart_folder.as_deref(), Some("s1"));

        rt.state.open_delete_smart_folder("s1");
        assert!(rt.state.dialog_confirm());
        rt.invalidate();
        rt.frame(4.0 / 60.0);
        assert_eq!(rt.state.dialog, None);
        assert_eq!(rt.state.dialog_smart_folder, None);
        assert_eq!(
            rt.state
                .smart_folders
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["s2"]
        );
        assert_eq!(
            rt.state.active_smart_folder, None,
            "a deleted open preset closes"
        );
        assert!(!live(&rt, "smart-folder-s1"));
    }

    #[test]
    fn smart_folder_edits_persist_to_a_live_library() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-smart");
        let lib = std::sync::Arc::new(lib);
        let mut state = smart_state();
        state.live_library = Some(lib.clone());
        state.filter.min_rating = Some(3);
        assert!(state.update_smart_folder_from_filter("s2"));
        assert!(state.delete_smart_folder_recorded("s1"));
        let saved = lib.load_smart_folders().expect("saved list");
        assert_eq!(saved.len(), 1);
        assert_eq!((saved[0].id.as_str(), saved[0].min_rating), ("s2", Some(3)));
        // Unknown ids are a no-op (and record nothing).
        let steps = state.undo.undo_len();
        assert!(!state.delete_smart_folder_recorded("missing"));
        assert!(!state.update_smart_folder_from_filter("missing"));
        state.open_delete_smart_folder("missing");
        assert_eq!(state.dialog, None);
        assert_eq!(state.smart_folders.len(), 1);
        assert_eq!(state.undo.undo_len(), steps);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn ids(state: &DesktopState) -> Vec<&str> {
        state.smart_folders.iter().map(|p| p.id.as_str()).collect()
    }

    fn stored_ids(lib: &crate::library::LiveLibrary) -> Vec<String> {
        lib.load_smart_folders()
            .expect("stored list")
            .into_iter()
            .map(|p| p.id)
            .collect()
    }

    /// Makes every write to the settings table fail (and reads keep working).
    fn block_meta_writes(lib: &crate::library::LiveLibrary) {
        rusqlite::Connection::open(&lib.db_path)
            .expect("second connection")
            .execute_batch(
                "CREATE TRIGGER no_meta_insert BEFORE INSERT ON schema_meta
                   BEGIN SELECT RAISE(ABORT, 'disk full'); END;
                 CREATE TRIGGER no_meta_update BEFORE UPDATE ON schema_meta
                   BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .expect("triggers");
    }

    #[test]
    fn undo_restores_a_deleted_or_overwritten_smart_folder() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-smart-undo");
        let lib = std::sync::Arc::new(lib);
        let mut state = smart_state();
        state.live_library = Some(lib.clone());
        assert!(state.save_smart_folders_to_library());

        // Delete the first preset (open): the toast offers Undo, which puts it back in place.
        state.active_smart_folder = Some("s1".to_string());
        state.open_delete_smart_folder("s1");
        assert!(state.dialog_confirm());
        assert_eq!(ids(&state), ["s2"]);
        assert_eq!(state.active_smart_folder, None);
        assert_eq!(stored_ids(&lib), ["s2"]);
        assert!(
            state.status_toast_offers_undo(),
            "the delete toast offers Undo"
        );
        assert!(state.undo_last_edit());
        assert_eq!(ids(&state), ["s1", "s2"], "restored at its old position");
        assert_eq!(state.smart_folders[0].min_rating, Some(5));
        assert_eq!(stored_ids(&lib), ["s1", "s2"]);
        // Redo deletes it again; undoing that restores it once more.
        assert!(state.redo_last_edit());
        assert_eq!(stored_ids(&lib), ["s2"]);
        assert!(state.undo_last_edit());
        assert_eq!(ids(&state), ["s1", "s2"]);

        // Overwrite s1's filter, rename it (not an undo step), then undo the overwrite: the old
        // filter comes back and the newer name stays.
        state.filter.min_rating = Some(2);
        state.filter.favourite_only = true;
        assert!(state.update_smart_folder_from_filter("s1"));
        assert_eq!(state.smart_folders[0].min_rating, Some(2));
        assert!(
            state.status_toast_offers_undo(),
            "the update toast offers Undo"
        );
        // Updating to the filter it already has records nothing.
        let steps = state.undo.undo_len();
        assert!(!state.update_smart_folder_from_filter("s1"));
        assert_eq!(state.undo.undo_len(), steps);
        assert!(state.rename_smart_folder("s1", "Top picks"));
        assert!(state.undo_last_edit());
        let s1 = &state.smart_folders[0];
        assert_eq!((s1.name.as_str(), s1.min_rating), ("Top picks", Some(5)));
        assert!(!s1.favourites_only);
        let stored = lib.load_smart_folders().unwrap();
        assert_eq!(
            (stored[0].name.as_str(), stored[0].min_rating),
            ("Top picks", Some(5))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn undoing_a_delete_never_replaces_a_newer_smart_folder() {
        let mut state = DesktopState {
            smart_folders: Vec::new(),
            ..DesktopState::default()
        };
        assert!(state.save_current_filter_as_smart_folder("First"));
        let first = state.smart_folders[0].id.clone();
        assert!(state.delete_smart_folder_recorded(&first));
        assert!(state.save_current_filter_as_smart_folder("Second"));
        let second = state.smart_folders[0].id.clone();
        assert_ne!(
            first, second,
            "a deleted preset's id is not handed out again"
        );
        assert!(state.undo_last_edit());
        let names: Vec<&str> = state
            .smart_folders
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, ["First", "Second"]);

        // A step whose preset is gone (a sync reload removed it) is a no-op, not a stuck stack.
        state.filter.min_rating = Some(1);
        assert!(state.update_smart_folder_from_filter(&second));
        state.smart_folders.retain(|p| p.id != second);
        assert!(state.undo_last_edit());
        assert_eq!(state.smart_folders.len(), 1);
        assert!(!state.undo.can_undo());
        assert_eq!(state.undo.redo_len(), 1, "the step moved on to Redo");
    }

    #[test]
    fn redo_cannot_delete_a_smart_folder_recreated_by_sync() {
        let mut state = smart_state();
        assert!(state.delete_smart_folder_recorded("s1"));
        state
            .smart_folders
            .push(crate::state::SmartFolderPreset::new("s1", "Synced"));
        assert!(!state.undo_last_edit());
        assert!(!state.undo.can_redo());
        assert_eq!(state.smart_folders.last().unwrap().name, "Synced");
    }

    #[test]
    fn failed_smart_folder_writes_roll_back_and_report_the_error() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-smart-fail");
        let lib = std::sync::Arc::new(lib);
        let mut state = smart_state();
        state.live_library = Some(lib.clone());
        assert!(state.save_smart_folders_to_library());
        state.active_smart_folder = Some("s1".to_string());
        state.filter.min_rating = Some(2);
        block_meta_writes(&lib);
        let steps = state.undo.undo_len();
        let error = Some("Could not save smart folders");

        // Save as a new Smart Folder: no false "Saved" toast, no unsaved preset left behind.
        state.status_toast = None;
        assert!(!state.save_current_filter_as_smart_folder("New one"));
        assert_eq!(ids(&state), ["s1", "s2"]);
        assert_eq!(state.status_toast.as_deref(), error);

        // Delete: the preset stays, in place and open.
        state.status_toast = None;
        state.open_delete_smart_folder("s1");
        assert!(!state.dialog_confirm());
        assert_eq!(ids(&state), ["s1", "s2"]);
        assert_eq!(state.active_smart_folder.as_deref(), Some("s1"));
        assert_eq!(state.status_toast.as_deref(), error);
        assert_eq!(state.dialog_smart_folder, None);

        // Update: the old filter stays.
        state.status_toast = None;
        assert!(!state.update_smart_folder_from_filter("s1"));
        assert_eq!(state.smart_folders[0].min_rating, Some(5));
        assert_eq!(state.status_toast.as_deref(), error);

        // Nothing was recorded, so no toast offers an Undo of a change that never happened.
        assert_eq!(state.undo.undo_len(), steps);
        assert!(!state.status_toast_offers_undo());
        assert_eq!(stored_ids(&lib), ["s1", "s2"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_smart_folder_undo_rolls_back_and_stays_undoable() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-smart-fail-undo");
        let lib = std::sync::Arc::new(lib);
        let mut state = smart_state();
        state.live_library = Some(lib.clone());
        assert!(state.delete_smart_folder_recorded("s1"));
        block_meta_writes(&lib);
        assert!(!state.undo_last_edit());
        assert_eq!(ids(&state), ["s2"], "the failed restore is rolled back");
        assert!(
            state.undo.can_undo(),
            "the step stays, so Undo can be tried again"
        );
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Could not save smart folders")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_smart_folder_opens_a_dialog_and_persists() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-smart-rename");
        let lib = std::sync::Arc::new(lib);
        let mut state = smart_state();
        state.live_library = Some(lib.clone());
        state.active_smart_folder = Some("s1".to_string());
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        let (x, y) = rt.find("smart-folder-s1").expect("smart folder row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let menu = rt.popup_menu().expect("smart folder menu");
        assert_eq!(menu.find("rename").unwrap().title(), "Rename Smart Folder…");
        rt.resolve_popup(Some("rename")).expect("pick");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.dialog, Some(Dialog::RenameSmartFolder));
        assert_eq!(
            rt.state.dialog_text, "Five stars",
            "prefilled with the current name"
        );

        // An empty name keeps the dialog open and changes nothing.
        rt.state.dialog_text = "   ".to_string();
        assert!(!rt.state.dialog_confirm());
        assert_eq!(rt.state.dialog, Some(Dialog::RenameSmartFolder));
        assert_eq!(rt.state.smart_folders[0].name, "Five stars");

        rt.state.dialog_text = "  Best of the best ".to_string();
        assert!(rt.state.dialog_confirm());
        assert_eq!(rt.state.dialog, None);
        assert_eq!(rt.state.dialog_smart_folder, None, "the target is cleared");
        let s1 = &rt.state.smart_folders[0];
        assert_eq!(
            (s1.id.as_str(), s1.name.as_str()),
            ("s1", "Best of the best")
        );
        assert_eq!(s1.min_rating, Some(5), "the filter is untouched");
        assert_eq!(rt.state.active_smart_folder.as_deref(), Some("s1"));
        let saved = lib.load_smart_folders().expect("saved list");
        assert_eq!(saved[0].name, "Best of the best");
        assert_eq!(saved.len(), 2);

        // Read-Only Mode refuses the rename and keeps the stored name.
        rt.state.open_rename_smart_folder("s2");
        rt.state.dialog_text = "Clips".to_string();
        rt.state.prefs.read_only_mode = true;
        assert!(!rt.state.dialog_confirm());
        assert_eq!(rt.state.smart_folders[1].name, "Videos");
        assert_eq!(lib.load_smart_folders().unwrap()[1].name, "Videos");
        rt.state.close_dialog();
        assert_eq!(rt.state.dialog_smart_folder, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn glyph_color(rt: &Runtime<DesktopState>, id: u32) -> Option<[f32; 4]> {
        let key = format!("folder-glyph-icon-{id}");
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key.as_str()))
            .map(|e| {
                let c = e.text_color.unwrap_or(e.fill);
                [c.r, c.g, c.b, c.a]
            })
    }

    #[test]
    fn folder_color_tints_the_folder_glyph() {
        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 0)]);
        let before = glyph_color(&rt, 1);
        let (x, y) = rt.find("folder-row-1").expect("tree row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let menu = rt.popup_menu().expect("folder menu");
        assert!(menu.find("color-rose").is_some(), "{:?}", menu.entries());
        assert!(menu.find("color-default").unwrap().is_checked());
        rt.resolve_popup(Some("color-rose")).expect("pick");
        rt.frame(0.1);
        rt.frame(2.0);
        let rose = FolderTint::Rose.color();
        assert_eq!(
            glyph_color(&rt, 1),
            Some([rose.r, rose.g, rose.b, rose.a]),
            "the glyph recolors on the next frame (was {before:?})"
        );
        assert_eq!(folder_tint(&rt.state, FolderId(1)), Some(FolderTint::Rose));
        let menu = folder_context_menu(false, Some(FolderTint::Rose), None, None, true);
        assert!(menu.find("color-rose").unwrap().is_checked());
        assert!(!menu.find("color-default").unwrap().is_checked());

        set_folder_tint(&mut rt.state, FolderId(1), None);
        rt.invalidate();
        rt.frame(2.1);
        rt.frame(4.0);
        assert_eq!(
            glyph_color(&rt, 1),
            before,
            "Default restores the theme color"
        );
    }

    #[test]
    fn folder_colors_persist_in_live_library_metadata() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-tint");
        let mut state = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            ..DesktopState::default()
        };
        set_folder_tint(&mut state, FolderId(6), Some(FolderTint::Emerald));
        assert_eq!(
            state
                .live_library
                .as_ref()
                .unwrap()
                .folder_colors()
                .get(&FolderId(6))
                .map(String::as_str),
            Some(FolderTint::Emerald.hex())
        );
        // A fresh load (another library in between) reads the color back from SQLite metadata.
        FOLDER_TINTS.with(|cell| *cell.borrow_mut() = FolderTints::default());
        assert_eq!(folder_tint(&state, FolderId(6)), Some(FolderTint::Emerald));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_icon_submenu_updates_glyph_preserves_tint_and_lock_and_respects_read_only() {
        let mut rt = runtime(vec![folder(1, None, "Cosplay", 609, 0)]);

        let glyph_label_for = |rt: &Runtime<DesktopState>, id: u32| -> Option<String> {
            let key = format!("folder-glyph-icon-{id}");
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key.as_str()))
                .and_then(|e| e.label)
        };

        assert_eq!(glyph_label_for(&rt, 1).as_deref(), Some("Folder"));

        // Apply Rose tint + pick Palette icon via the right-click context menu.
        set_folder_tint(&mut rt.state, FolderId(1), Some(FolderTint::Rose));
        rt.invalidate();
        rt.frame(0.05);
        let (x, y) = rt.find("folder-row-1").expect("folder 1");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.1);
        let menu = rt.popup_menu().expect("folder context menu");
        assert!(menu.find("icon-default").unwrap().is_checked());
        assert!(menu.find("icon-palette").is_some());
        rt.resolve_popup(Some("icon-palette"))
            .expect("pick palette");
        rt.frame(0.2);
        rt.frame(2.0);

        assert_eq!(
            rt.state
                .folder(FolderId(1))
                .and_then(|f| f.icon())
                .as_deref(),
            Some("palette")
        );
        assert_eq!(glyph_label_for(&rt, 1).as_deref(), Some("Palette"));
        let rose = FolderTint::Rose.color();
        assert_eq!(
            glyph_color(&rt, 1),
            Some([rose.r, rose.g, rose.b, rose.a]),
            "custom folder icon inherits the folder's color tint"
        );

        let menu = folder_context_menu(
            false,
            Some(FolderTint::Rose),
            Some(crate::folder_icons::FolderIcon::Palette),
            None,
            true,
        );
        assert!(menu.find("icon-palette").unwrap().is_checked());
        assert!(!menu.find("icon-default").unwrap().is_checked());

        // Read-Only Mode blocks changing the folder icon.
        rt.state.prefs.read_only_mode = true;
        set_folder_icon(
            &mut rt.state,
            FolderId(1),
            Some(crate::folder_icons::FolderIcon::Star),
        );
        assert_eq!(
            rt.state
                .folder(FolderId(1))
                .and_then(|f| f.icon())
                .as_deref(),
            Some("palette"),
            "Read-Only Mode must not modify the folder icon"
        );
        rt.state.prefs.read_only_mode = false;

        // Reset back to Default Icon via helper.
        set_folder_icon(&mut rt.state, FolderId(1), None);
        rt.invalidate();
        rt.frame(2.1);
        assert_eq!(rt.state.folder(FolderId(1)).and_then(|f| f.icon()), None);
        assert_eq!(glyph_label_for(&rt, 1).as_deref(), Some("Folder"));

        // Locked vault preserves the lock glyph even when it carries a custom icon,
        // omits the Folder Icon submenu, and refuses icon mutations until unlocked.
        if let Some(f) = rt.state.folders.iter_mut().find(|f| f.id == FolderId(1)) {
            f.eagle_extra_json = Some(r#"{"password":"vault-hash","icon":"star"}"#.into());
        }
        rt.state.touch_folder_tree();
        rt.invalidate();
        rt.frame(2.2);
        assert_eq!(
            glyph_label_for(&rt, 1).as_deref(),
            Some("Locked"),
            "locked folder must preserve the lock indicator"
        );
        let locked_menu = folder_context_menu(false, None, None, None, false);
        assert!(
            locked_menu.find("icon-palette").is_none()
                && locked_menu.find("icon-default").is_none(),
            "locked folder context menu must omit Folder Icon submenu"
        );
        set_folder_icon(
            &mut rt.state,
            FolderId(1),
            Some(crate::folder_icons::FolderIcon::Flame),
        );
        assert_eq!(
            rt.state
                .folder(FolderId(1))
                .and_then(|f| f.icon())
                .as_deref(),
            Some("star"),
            "locked folder icon must not be modified before unlocking"
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("unlock"),
            "refusing locked folder icon edit must surface an unlock toast"
        );

        // Clean up thread-local tint state for later tests.
        set_folder_tint(&mut rt.state, FolderId(1), None);
    }

    #[test]
    fn folder_icons_persist_in_live_library_and_preserve_sibling_extras() {
        let (lib, dir) = crate::library::tests::seeded_library("sidebar-icon");
        let db_path = lib.db_path.clone();
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open db");
            conn.execute(
                "UPDATE folders SET eagle_extra_json = ?1 WHERE id = 6",
                [r#"{"passwordTips":"hint","customKey":"keep"}"#],
            )
            .expect("seed sibling extras");
        }
        let mut state = DesktopState {
            live_library: Some(std::sync::Arc::new(lib)),
            ..DesktopState::default()
        };
        set_folder_icon(
            &mut state,
            FolderId(6),
            Some(crate::folder_icons::FolderIcon::Star),
        );
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open db");
            let extra: String = conn
                .query_row(
                    "SELECT eagle_extra_json FROM folders WHERE id = 6",
                    [],
                    |r| r.get(0),
                )
                .expect("read extra");
            let parsed: serde_json::Value = serde_json::from_str(&extra).expect("json");
            assert_eq!(parsed["icon"], "star");
            assert_eq!(parsed["passwordTips"], "hint");
            assert_eq!(parsed["customKey"], "keep");
        }
        set_folder_icon(&mut state, FolderId(6), None);
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open db");
            let extra: String = conn
                .query_row(
                    "SELECT eagle_extra_json FROM folders WHERE id = 6",
                    [],
                    |r| r.get(0),
                )
                .expect("read extra");
            let parsed: serde_json::Value = serde_json::from_str(&extra).expect("json");
            assert!(parsed.get("icon").is_none());
            assert_eq!(parsed["customKey"], "keep");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn updating_a_smart_folder_from_filter_preserves_rich_criteria() {
        let mut state = DesktopState::default();
        let tag_id = phoenix_core::TagId(42);
        state.tag_catalog.insert(
            tag_id,
            crate::state::TagDisplayInfo {
                name: "portrait".to_string(),
                group: "General".to_string(),
            },
        );
        state.smart_folders = vec![crate::state::SmartFolderPreset::new("smart-1", "My Preset")];
        state.filter.min_rating = Some(4);
        state.filter.tags = vec![phoenix_core::TagPredicate::Has(tag_id)];
        state.filter.oklab_bins = vec![7];
        state.search_query = "  sunset  ".to_string();
        state.untagged_only = true;
        state.unsorted_only = true;

        assert!(state.update_smart_folder_from_filter("smart-1"));

        let updated = state
            .smart_folders
            .iter()
            .find(|p| p.id == "smart-1")
            .expect("preset kept");
        assert_eq!(updated.name, "My Preset");
        assert_eq!(updated.min_rating, Some(4));
        assert_eq!(updated.tags, vec!["portrait".to_string()]);
        assert_eq!(updated.oklab_bins, vec![7]);
        assert_eq!(updated.search_query, "sunset");
        assert!(updated.untagged_only);
        assert!(updated.unsorted_only);
    }

    #[test]
    fn footer_carries_the_library_switcher_and_read_only_lock() {
        let state = DesktopState {
            library_name: "Cosplay.library".to_string(),
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (204.0, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert_eq!(
            text_of(&rt, "sidebar-library-switcher-name"),
            "Cosplay.library"
        );
        let footer = element(&rt, "sidebar-footer").rect;
        for key in [
            "sidebar-library-switcher",
            "sidebar-readonly-toggle",
            "sidebar-pair",
            "sidebar-settings",
        ] {
            let r = element(&rt, key).rect;
            assert!(
                r[0] >= footer[0] - 0.5 && r[0] + r[2] <= footer[0] + footer[2] + 0.5,
                "{key} {r:?} fits the 204 pt footer {footer:?}"
            );
        }
        let switcher = element(&rt, "sidebar-library-switcher").rect;
        assert!(
            switcher[0] < footer[0] + 12.0,
            "switcher sits on the left edge"
        );
        assert!(rt.presented("sidebar-library-readonly-pill").is_none());

        click(&mut rt, "sidebar-readonly-toggle");
        assert!(rt.state.is_read_only());
        assert!(
            rt.presented("sidebar-library-readonly-pill").is_some(),
            "amber lock pill"
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap()
                .contains("Read-only mode enabled")
        );

        click(&mut rt, "sidebar-library-switcher");
        assert!(rt.state.library_switcher_open);
    }

    #[test]
    fn read_only_mode_refuses_new_folders() {
        let mut state = DesktopState {
            folders: vec![folder(1, None, "Root", 3, 0)],
            ..DesktopState::default()
        };
        state.prefs.read_only_mode = true;
        assert!(create_folder(&mut state, None).is_none());
        assert_eq!(state.folders.len(), 1);
        assert!(
            state
                .status_toast
                .as_deref()
                .unwrap()
                .starts_with("Read-only mode is on")
        );
    }

    #[test]
    fn the_last_folder_scrolls_clear_of_the_bottom_fade() {
        let folders: Vec<Folder> = (0..80)
            .map(|i| folder(i + 1, None, &format!("Folder {i}"), 10, 0))
            .collect();
        let rt = runtime(folders);
        let tree = element(&rt, "folder-tree").rect;
        let expected_rows_h = 80.0 * ROW_HEIGHT;
        assert!(
            tree[3] >= expected_rows_h + TREE_END_PAD - 0.5,
            "folder-tree height {} should include {} pt bottom pad past {} pt of rows",
            tree[3],
            TREE_END_PAD,
            expected_rows_h
        );
    }

    // ── Long selected folder name marquee ───────────────────────────────────────────────

    const LONG_NAME: &str = "THE ANIMATION ブレイクダウン Collected Keyframes Archive";

    fn marquee_runtime(active: Option<u32>) -> Runtime<DesktopState> {
        let mut rt = runtime(vec![
            folder(1, None, LONG_NAME, 1_204, 0),
            folder(2, None, "Kyoto", 40, 0),
            folder(3, None, &format!("{LONG_NAME} II"), 3, 0),
        ]);
        rt.update(|s, _| s.active_folder = active.map(FolderId));
        rt.frame(0.0);
        rt
    }

    #[test]
    fn marquee_track_holds_pans_holds_and_returns() {
        use crate::state::{FOLDER_MARQUEE_HOLD_S, folder_marquee_offset};
        assert_eq!(folder_marquee_travel(100.0, 120.0), 0.0, "fits: static");
        assert_eq!(
            folder_marquee_travel(120.4, 120.0),
            0.0,
            "sub-pixel cut: static"
        );
        let travel = folder_marquee_travel(220.0, 120.0);
        assert!(travel >= 100.0, "travel clears the overflow: {travel}");
        let [hold, pan, hold_end, back] = folder_marquee_phases(travel);
        assert_eq!(hold, FOLDER_MARQUEE_HOLD_S);
        assert!(
            (28.0..=36.0).contains(&(f64::from(travel) / pan)),
            "gentle reading speed"
        );
        assert_eq!(folder_marquee_offset(travel, 0.0), 0.0);
        assert_eq!(
            folder_marquee_offset(travel, hold - 0.01),
            0.0,
            "holds at the start"
        );
        let mid = folder_marquee_offset(travel, hold + pan / 2.0);
        assert!((mid + travel / 2.0).abs() < 0.5, "pans linearly: {mid}");
        assert!(
            (folder_marquee_offset(travel, hold + pan + 0.5) + travel).abs() < 0.01,
            "holds at the end"
        );
        let period = hold + pan + hold_end + back;
        assert!(
            folder_marquee_offset(travel, period - back / 2.0) < 0.0,
            "glides back"
        );
        assert_eq!(folder_marquee_offset(travel, period + 0.2), 0.0, "loops");
        assert_eq!(folder_marquee_offset(0.0, 3.0), 0.0);
        // The rendered keyframes are the same track.
        let beats = marquee_track(travel);
        assert_eq!(beats.len(), 5);
        assert!((beats[4].at - period).abs() < 1e-9);
        assert_eq!(beats[2].translate, [-travel.round(), 0.0]);
    }

    #[test]
    fn selected_long_folder_name_scrolls_inside_its_slot() {
        let mut rt = marquee_runtime(Some(1));
        assert!(rt.state.has_active_folder_marquee());
        let travel = rt.state.active_folder_marquee_travel();
        assert!(travel > 0.0);
        rt.state.viewer_clock_s = crate::state::FOLDER_MARQUEE_HOLD_S + 1.0;
        assert!(
            rt.state.active_folder_marquee_offset() < 0.0,
            "non-zero offset mid-pan"
        );

        let clip = element(&rt, "folder-name-1-clip");
        let glyph = element(&rt, "folder-glyph-1");
        let count = element(&rt, "folder-count-1");
        assert!(clip.clips, "the full name is clipped to its slot");
        assert!(
            clip.rect[0] >= glyph.rect[0] + glyph.rect[2],
            "never over the glyph"
        );
        assert!(
            clip.rect[0] + clip.rect[2] <= count.rect[0] + 0.5,
            "never over the count"
        );
        // The geometry the marquee is computed from matches the laid-out slot.
        let room = folder_label_room(&rt.state, 0, &format_count(1_204));
        assert!(
            (clip.rect[2] - room).abs() <= 1.0,
            "room {room} vs slot {:?}",
            clip.rect
        );
        let label = element(
            &rt,
            &format!("folder-name-1-marquee-{}", travel.round() as u32),
        );
        assert_eq!(
            label.text.as_deref(),
            Some(LONG_NAME),
            "the whole name, not an ellipsis"
        );
        assert!(!label.truncate);
        assert!(
            label.rect[2] > clip.rect[2],
            "the name is wider than its slot"
        );

        // Unselected long rows stay plain truncating text.
        let other = element(&rt, "folder-name-3");
        assert!(other.truncate, "unselected rows never scroll");
        assert!(!live(&rt, "folder-name-3-clip"));
    }

    #[test]
    fn short_or_unselected_names_stay_static() {
        let rt = marquee_runtime(Some(2));
        assert!(!rt.state.has_active_folder_marquee());
        assert_eq!(rt.state.active_folder_marquee_offset(), 0.0);
        assert!(!live(&rt, "folder-name-2-clip"));
        assert_eq!(text_of(&rt, "folder-name-2"), "Kyoto");

        let mut rt = marquee_runtime(None);
        rt.state.viewer_clock_s = 4.0;
        assert!(!rt.state.has_active_folder_marquee());
        assert_eq!(rt.state.active_folder_marquee_offset(), 0.0);
        assert!(!live(&rt, "folder-name-1-clip"));

        let mut rt = marquee_runtime(Some(1));
        rt.update(|s, _| s.sidebar_collapsed = true);
        assert!(
            !rt.state.has_active_folder_marquee(),
            "a collapsed rail never scrolls"
        );
    }

    #[test]
    fn the_marquee_actually_pans_on_the_render_clock() {
        let mut rt = marquee_runtime(Some(1));
        let travel = rt.state.active_folder_marquee_travel();
        let key = format!("folder-name-1-marquee-{}", travel.round() as u32);
        let clip = element(&rt, "folder-name-1-clip").rect;
        let at_rest = rt.presented(&key).expect("label").0;
        assert!(
            (at_rest[0] - clip[0]).abs() < 0.5,
            "starts flush: {at_rest:?} {clip:?}"
        );
        // Past the opening hold, the label has moved left, never further than its travel.
        let mut t = 0.0;
        while t < crate::state::FOLDER_MARQUEE_HOLD_S + 1.5 {
            rt.frame(0.05);
            t += 0.05;
        }
        let moving = rt.presented(&key).expect("label").0;
        let shift = clip[0] - moving[0];
        assert!(
            shift > 1.0 && shift <= travel + 0.5,
            "pans left: shift {shift}, travel {travel}"
        );
    }

    #[test]
    fn label_room_matches_nested_and_pinned_rows() {
        let mut folders = vec![
            folder(1, None, "Photography", 900, 0),
            folder(2, Some(1), "Travel", 300, 0),
            folder(3, Some(2), LONG_NAME, 12_345, 0),
        ];
        for i in 10..60 {
            folders.push(folder(i, None, &format!("zz filler {i}"), i, 0));
        }
        folders[2].pinned = true;
        let mut rt = runtime(folders);
        rt.update(|s, _| {
            s.sidebar_expanded.insert(FolderId(1));
            s.sidebar_expanded.insert(FolderId(2));
            s.touch_folder_rows();
            s.active_folder = Some(FolderId(3));
        });
        rt.frame(0.0);
        let travel = rt.state.active_folder_marquee_travel();
        assert!(travel > 0.0);
        let clip = element(&rt, "folder-name-3-clip");
        let room = folder_label_room(&rt.state, 2, &format_count(12_345));
        assert!(
            (clip.rect[2] - room).abs() <= 1.0,
            "nested room {room} vs {:?}",
            clip.rect
        );
        if live(&rt, "pinned-name-3-clip") {
            let pinned = element(&rt, "pinned-name-3-clip");
            let room = pinned_label_room(&rt.state, &format_count(12_345));
            assert!(
                (pinned.rect[2] - room).abs() <= 1.0,
                "pinned room {room} vs {:?}",
                pinned.rect
            );
        } else {
            panic!("the active pinned row scrolls its long name too");
        }
    }

    fn switcher_view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        let theme = PhoenixTheme::for_mode(state.dark);
        let mut root = col()
            .w_full()
            .h_full()
            .child(sidebar_view(state, &theme, cx));
        if state.library_switcher_open {
            root = root.child(library_switcher_popover(state, &theme));
        }
        root
    }

    #[test]
    fn the_library_switcher_offers_sync_from_eagle_for_adopted_libraries() {
        let state = DesktopState {
            library_switcher_open: true,
            ..DesktopState::default()
        };
        let mut rt = Runtime::new(state, switcher_view, (1200.0, 900.0), Env::new(true, 2.0));
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(rt.presented("library-switcher-sync-eagle").is_none());

        rt.update(|s, _| {
            s.live_library = Some(crate::state::test_adopted_eagle_library("switcher"));
        });
        rt.frame(0.5);
        let sync = element(&rt, "library-switcher-sync-eagle").rect;
        let open = element(&rt, "library-switcher-open").rect;
        assert!(
            sync[1] + sync[3] <= open[1] + 0.5,
            "sits right above Open Library…"
        );
        click(&mut rt, "library-switcher-sync-eagle");
        assert!(!rt.state.library_switcher_open, "closes the menu");
        assert_eq!(rt.state.dialog, Some(crate::dialogs::Dialog::SyncSources));
    }

    #[test]
    fn sidebar_context_menu_offers_lock_folder_on_unlocked_subfolders_and_chain_relocks() {
        let mut vault = folder(1, None, "Vault", 3, 0);
        vault.eagle_extra_json = Some(r#"{"password":"vault-pass"}"#.into());
        let plain_sub = folder(2, Some(1), "Subfolder", 2, 0);
        let mut nested_vault = folder(3, Some(2), "Inner Vault", 1, 0);
        nested_vault.eagle_extra_json = Some(r#"{"password":"inner-pass"}"#.into());
        let public = folder(4, None, "Public", 5, 0);

        let mut rt = runtime(vec![vault, plain_sub, nested_vault, public]);
        rt.update(|s, _| {
            s.sidebar_expanded.insert(FolderId(1));
            s.sidebar_expanded.insert(FolderId(2));
            s.touch_folder_tree();
        });
        rt.frame(0.0);

        // 1. Locked vault and locked subfolder do NOT offer Lock Folder.
        for id in [1_u32, 2, 4] {
            let (x, y) = rt.find(&format!("folder-row-{id}")).expect("folder row");
            rt.secondary_down(x, y);
            rt.secondary_up(x, y);
            rt.frame(0.0);
            let menu = rt.popup_menu().expect("folder menu");
            assert!(
                menu.find("relock").is_none(),
                "folder {id} must not offer Lock Folder before unlock"
            );
            rt.resolve_popup(None).expect("dismiss");
            rt.frame(0.0);
        }

        // 2. Unlock Vault (1) and Inner Vault (3); right-clicking plain subfolder (2) offers
        //    "Lock Folder" and picking it chain-relocks both Vault (1) and Inner Vault (3).
        rt.update(|s, _| {
            assert!(s.try_unlock_folder(FolderId(1), "vault-pass"));
            assert!(s.try_unlock_folder(FolderId(3), "inner-pass"));
        });
        rt.frame(0.0);

        let (x, y) = rt.find("folder-row-2").expect("subfolder row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let menu = rt.popup_menu().expect("subfolder menu");
        assert!(
            menu.find("relock").is_some(),
            "unlocked subfolder inside protected ancestor must offer Lock Folder"
        );
        rt.resolve_popup(Some("relock")).expect("pick relock");
        rt.frame(0.0);

        assert!(rt.state.is_folder_locked(FolderId(1)));
        assert!(rt.state.is_folder_locked(FolderId(2)));
        assert!(rt.state.is_folder_locked(FolderId(3)));
        assert!(!rt.state.unlocked_folders.contains_key(&FolderId(1)));
        assert!(!rt.state.unlocked_folders.contains_key(&FolderId(3)));
    }

    #[test]
    fn sidebar_tag_groups_section_collapses_filters_and_offers_context_menu() {
        use phoenix_core::{TagGroup, TagGroupId, TagId};
        let mut state = DesktopState {
            tag_groups: vec![
                TagGroup {
                    id: TagGroupId(1),
                    name: "Lighting".into(),
                    color_hex: "#F76B15".into(),
                    collapsed_by_default: false,
                },
                TagGroup {
                    id: TagGroupId(2),
                    name: "Composition".into(),
                    color_hex: "#3E63DD".into(),
                    collapsed_by_default: false,
                },
            ],
            ..DesktopState::default()
        };
        state.tag_catalog.insert(
            TagId(10),
            crate::state::TagDisplayInfo {
                name: "rim-light".into(),
                group: "Lighting".into(),
            },
        );

        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        assert!(rt.presented("sidebar-tag-groups-label-text").is_some());
        assert!(rt.presented("tag-group-1").is_some());
        assert!(rt.presented("tag-group-2").is_some());

        // Collapse and expand the sidebar Tag Groups section.
        click(&mut rt, "sidebar-tag-groups-label-lead");
        assert!(rt.state.sidebar_tag_groups_collapsed);
        assert!(
            !rt.elements()
                .into_iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some("tag-group-1")),
            "collapsed section hides group rows"
        );

        click(&mut rt, "sidebar-tag-groups-label-lead");
        assert!(!rt.state.sidebar_tag_groups_collapsed);
        assert!(rt.presented("tag-group-1").is_some());

        // Clicking a Tag Group row activates the group filter.
        click(&mut rt, "tag-group-1");
        assert_eq!(rt.state.active_tag_group, Some(TagGroupId(1)));

        // Right-clicking offers Filter, Rename, Delete.
        let (x, y) = rt.find("tag-group-1").expect("tag group row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let menu = rt.popup_menu().expect("tag group context menu");
        assert!(menu.find("filter").is_some());
        assert!(menu.find("rename").is_some());
        assert!(menu.find("delete").is_some());
    }

    #[test]
    fn sidebar_board_context_menu_opens_rename_and_delete_confirmation_dialogs() {
        let mut state = DesktopState::default();
        state.board.boards = vec![phoenix_core::board::Moodboard::new(
            "b-ctx",
            "Board 1",
            1_700_000_000_000,
        )];

        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        // Clicking "+" in the Boards header opens the naming modal rather than silently creating.
        click(&mut rt, "sidebar-board-add");
        assert_eq!(rt.state.dialog, Some(Dialog::CreateBoard));
        assert_eq!(rt.state.dialog_text, "Board 2");
        rt.state.close_dialog();
        rt.invalidate();
        rt.frame(1.0 / 60.0);

        // Right-clicking the board row offers Rename Board… and Delete Board….
        let (x, y) = rt.find("board-row-b-ctx").expect("board row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(2.0 / 60.0);
        let menu = rt.popup_menu().expect("board context menu");
        assert!(menu.find("rename").is_some());
        assert!(menu.find("delete").is_some());

        // Choosing Rename opens Dialog::RenameBoard prefilled with the board's current name.
        rt.resolve_popup(Some("rename")).expect("pick rename");
        rt.frame(3.0 / 60.0);
        assert_eq!(rt.state.dialog, Some(Dialog::RenameBoard));
        assert_eq!(rt.state.dialog_text, "Board 1");
        rt.state.dialog_text = "Concept Refs".to_string();
        assert!(rt.state.dialog_confirm());
        assert_eq!(rt.state.board.boards[0].name, "Concept Refs");
        rt.invalidate();
        rt.frame(4.0 / 60.0);

        // Choosing Delete opens Dialog::DeleteBoard without deleting the board yet.
        let (x, y) = rt.find("board-row-b-ctx").expect("board row after rename");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(5.0 / 60.0);
        rt.resolve_popup(Some("delete")).expect("pick delete");
        rt.frame(6.0 / 60.0);
        assert_eq!(rt.state.dialog, Some(Dialog::DeleteBoard));
        assert_eq!(
            rt.state.board.boards.len(),
            1,
            "sidebar delete must gate on confirmation dialog"
        );
        // Confirming deletes the board.
        assert!(rt.state.dialog_confirm());
        assert!(rt.state.board.boards.is_empty());
    }

    #[test]
    fn sidebar_hierarchical_tag_tree_expands_filters_and_respects_read_only() {
        use phoenix_core::{TagGroup, TagGroupId, TagId, TagPredicate};

        let mut state = DesktopState {
            tag_groups: vec![TagGroup {
                id: TagGroupId(1),
                name: "Style".into(),
                color_hex: "#14b8a6".into(),
                collapsed_by_default: false,
            }],
            ..DesktopState::default()
        };
        state.tag_catalog.insert(
            TagId(1),
            crate::state::TagDisplayInfo {
                name: "lighting".into(),
                group: "Style".into(),
            },
        );
        state.tag_catalog.insert(
            TagId(2),
            crate::state::TagDisplayInfo {
                name: "studio".into(),
                group: "Style".into(),
            },
        );
        state.tag_catalog.insert(
            TagId(3),
            crate::state::TagDisplayInfo {
                name: "rim".into(),
                group: "General".into(),
            },
        );
        state.tag_parents.insert(TagId(2), TagId(1));
        state.tag_parents.insert(TagId(3), TagId(2));
        state.tag_recursive_counts.insert(TagId(1), 5);
        state.tag_recursive_counts.insert(TagId(2), 3);
        state.tag_recursive_counts.insert(TagId(3), 2);

        // Initially only root `lighting` is flattened; expanding reveals `studio`, then `rim`.
        let rows0 = flatten_visible_tag_rows(&state);
        assert_eq!(rows0.len(), 1);
        assert_eq!(rows0[0].tag_id, TagId(1));
        assert_eq!(rows0[0].depth, 0);
        assert!(rows0[0].has_children);
        assert_eq!(rows0[0].item_count, 5);

        let mut rt = Runtime::new(
            state,
            sidebar_test_view,
            (SIDEBAR_WIDTH, 1100.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        // Both flat Tag Groups and hierarchical Tags tree coexist cleanly.
        assert!(rt.presented("sidebar-tag-groups-label-text").is_some());
        assert!(rt.presented("sidebar-tags-label-text").is_some());
        assert!(rt.presented("tag-tree-row-1").is_some());
        assert!(rt.presented("tag-tree-row-2").is_none());

        // Clicking chevron expands `lighting` -> reveals `studio` at depth 1.
        click(&mut rt, "tag-tree-chevron-1");
        rt.frame(1.0);
        assert!(rt.state.sidebar_tags_expanded.contains(&TagId(1)));
        assert!(rt.presented("tag-tree-row-2").is_some());
        assert!(rt.presented("tag-tree-row-3").is_none());

        // Clicking chevron on `studio` reveals `rim` at depth 2.
        click(&mut rt, "tag-tree-chevron-2");
        rt.frame(2.0);
        assert!(rt.state.sidebar_tags_expanded.contains(&TagId(2)));
        assert!(rt.presented("tag-tree-row-3").is_some());
        let rows2 = flatten_visible_tag_rows(&rt.state);
        assert_eq!(
            rows2
                .iter()
                .map(|r| (r.tag_id, r.depth, r.item_count))
                .collect::<Vec<_>>(),
            vec![(TagId(1), 0, 5), (TagId(2), 1, 3), (TagId(3), 2, 2)]
        );

        // Clicking a parent tag filters recursively by default (`Has`).
        click(&mut rt, "tag-tree-row-1");
        assert_eq!(rt.state.filter.tags, vec![TagPredicate::Has(TagId(1))]);

        // Context menu on a child tag offers Exact filter, New Child, Move Under, and Move to Root.
        let (x, y) = rt.find("tag-tree-row-2").expect("child tag row");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let menu = rt.popup_menu().expect("tag tree menu");
        assert!(menu.find("filter_recursive").is_some());
        assert!(menu.find("filter_exact").is_some());
        assert!(menu.find("new_child").is_some());
        assert!(menu.find("reparent").is_some());
        assert!(menu.find("promote_root").is_some());
        rt.resolve_popup(Some("filter_exact")).expect("pick exact");
        rt.frame(0.0);
        assert_eq!(rt.state.filter.tags, vec![TagPredicate::HasExact(TagId(2))]);

        // Read-Only Mode disables mutating context-menu entries while keeping filter entries enabled.
        rt.state.prefs.read_only_mode = true;
        rt.invalidate();
        rt.frame(0.0);
        let (x, y) = rt.find("tag-tree-row-2").expect("child tag row ro");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let ro_menu = rt.popup_menu().expect("ro tag tree menu");
        assert!(ro_menu.find("filter_recursive").unwrap().is_enabled());
        assert!(!ro_menu.find("new_child").unwrap().is_enabled());
        assert!(!ro_menu.find("reparent").unwrap().is_enabled());
        assert!(!ro_menu.find("promote_root").unwrap().is_enabled());
        assert!(!ro_menu.find("delete").unwrap().is_enabled());

        // Drop-target validation suppresses invalid highlights (self, descendant, current parent, RO).
        rt.state.prefs.read_only_mode = false;
        assert!(
            !can_drop_tag_onto(&rt.state, TagId(1), Some(TagId(1))),
            "self drop"
        );
        assert!(
            !can_drop_tag_onto(&rt.state, TagId(1), Some(TagId(2))),
            "direct child drop"
        );
        assert!(
            !can_drop_tag_onto(&rt.state, TagId(1), Some(TagId(3))),
            "descendant drop"
        );
        assert!(
            !can_drop_tag_onto(&rt.state, TagId(2), Some(TagId(1))),
            "already current parent"
        );
        assert!(
            !can_drop_tag_onto(&rt.state, TagId(1), None),
            "already root"
        );
        assert!(
            can_drop_tag_onto(&rt.state, TagId(3), Some(TagId(1))),
            "promote under grandparent"
        );
        assert!(
            can_drop_tag_onto(&rt.state, TagId(2), None),
            "promote to root"
        );
        rt.state.prefs.read_only_mode = true;
        assert!(
            !can_drop_tag_onto(&rt.state, TagId(2), None),
            "read-only blocks drops"
        );
    }

    #[test]
    fn sidebar_roving_arrow_keys_navigate_and_expand_trees() {
        use rune::Mods;
        let mut rt = runtime(vec![
            folder(1, None, "Alpha", 1, 0),
            folder(2, Some(1), "Child", 1, 0),
            folder(3, None, "Beta", 1, 1),
        ]);
        rt.state.sidebar_expanded.clear();
        rt.state.touch_folder_rows();
        rt.frame(0.0);
        // Click focuses `folder-row-1` (and opens/expands Alpha).
        click(&mut rt, "folder-row-1");
        // Left collapses Alpha; Right expands Alpha again.
        rt.key(KeyEvent {
            key: Key::Left,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.sidebar_expanded.contains(&FolderId(1)));
        rt.key(KeyEvent {
            key: Key::Right,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.sidebar_expanded.contains(&FolderId(1)));
        let focused = |rt: &Runtime<DesktopState>| {
            rt.elements()
                .into_iter()
                .find(|e| e.focused)
                .and_then(|e| e.key)
        };
        // Down moves focus to Child (`folder-row-2`), Enter opens it.
        rt.key(KeyEvent {
            key: Key::Down,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(focused(&rt).as_deref(), Some("folder-row-2"));
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active_folder, Some(FolderId(2)));
        // Left moves focus back to parent Alpha (`folder-row-1`), second Left collapses Alpha.
        rt.key(KeyEvent {
            key: Key::Left,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(focused(&rt).as_deref(), Some("folder-row-1"));
        rt.key(KeyEvent {
            key: Key::Left,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.sidebar_expanded.contains(&FolderId(1)));
        // End jumps to Beta (`folder-row-3`), Enter opens it.
        rt.key(KeyEvent {
            key: Key::End,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(focused(&rt).as_deref(), Some("folder-row-3"));
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active_folder, Some(FolderId(3)));
        // Home jumps back to Alpha (`folder-row-1`), Enter opens it.
        rt.key(KeyEvent {
            key: Key::Home,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(focused(&rt).as_deref(), Some("folder-row-1"));
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active_folder, Some(FolderId(1)));
    }

    #[test]
    fn sidebar_tree_keys_ignored_when_viewer_dialog_lock_or_capture_active() {
        use rune::Mods;
        let mut rt = runtime(vec![
            folder(1, None, "Alpha", 1, 0),
            folder(2, Some(1), "Child", 1, 0),
            folder(3, None, "Beta", 1, 1),
        ]);
        rt.state.sidebar_expanded.insert(FolderId(1));
        rt.state.touch_folder_rows();
        rt.frame(0.0);
        click(&mut rt, "folder-row-1");
        let focused = |rt: &Runtime<DesktopState>| {
            rt.elements()
                .into_iter()
                .find(|e| e.focused)
                .and_then(|e| e.key)
        };
        assert_eq!(focused(&rt).as_deref(), Some("folder-row-1"));

        type GuardToggle = (&'static str, fn(&mut DesktopState, bool));
        let cases: &[GuardToggle] = &[
            ("viewer_open", |s, on| s.viewer_open = on),
            ("dialog", |s, on| {
                s.dialog = on.then_some(crate::dialogs::Dialog::RenameFolder(FolderId(1)));
            }),
            ("lock.locked", |s, on| s.lock.locked = on),
            ("capturing_shortcut", |s, on| {
                s.capturing_shortcut = on.then_some(crate::state::ShortcutAction::OpenViewer);
            }),
            ("filter_popover_open", |s, on| s.filter_popover_open = on),
            ("app_menu.open", |s, on| s.app_menu.open = on),
            ("smart_folder_editor_open", |s, on| {
                s.smart_folder_editor_open = on
            }),
        ];

        for &(label, toggle) in cases {
            toggle(&mut rt.state, true);
            rt.key(KeyEvent {
                key: Key::Down,
                mods: Mods::default(),
            });
            rt.key(KeyEvent {
                key: Key::Left,
                mods: Mods::default(),
            });
            assert_eq!(
                focused(&rt).as_deref(),
                Some("folder-row-1"),
                "focused sidebar row must ignore Down while {label} is active"
            );
            assert!(
                rt.state.sidebar_expanded.contains(&FolderId(1)),
                "focused sidebar row must ignore Left collapse while {label} is active"
            );
            toggle(&mut rt.state, false);
        }
    }

    #[test]
    fn flatten_visible_folder_rows_surfaces_cyclic_folders_at_depth_zero_and_hides_collapsed_children()
     {
        let folders = vec![
            folder(1, None, "Root", 1, 0),
            folder(2, Some(1), "CollapsedChild", 1, 0),
            folder(3, Some(4), "CycleA", 1, 1),
            folder(4, Some(3), "CycleB", 1, 2),
            folder(5, Some(5), "SelfParent", 1, 3),
        ];
        let rows = flatten_visible_folder_rows(&folders, &HashSet::new(), "");
        let ids_and_depths: Vec<(u32, u32)> =
            rows.iter().map(|r| (r.folder_id.0, r.depth)).collect();
        // Root and SelfParent appear at depth 0; CollapsedChild stays hidden; CycleA and CycleB
        // surface at depth 0 instead of disappearing silently.
        assert_eq!(ids_and_depths, vec![(1, 0), (5, 0), (3, 0), (4, 0)]);

        // Filtered walk also treats self-parent folder as a root without dropping it.
        let filtered = flatten_visible_folder_rows(&folders, &HashSet::new(), "selfparent");
        assert_eq!(
            filtered.iter().map(|r| r.folder_id.0).collect::<Vec<_>>(),
            vec![5]
        );

        // Filtered walk surfaces matching folders in disconnected 2-node cycles at depth 0.
        let filtered_cycle = flatten_visible_folder_rows(&folders, &HashSet::new(), "cycle");
        assert_eq!(
            filtered_cycle
                .iter()
                .map(|r| (r.folder_id.0, r.depth))
                .collect::<Vec<_>>(),
            vec![(3, 0), (4, 0)]
        );
        let filtered_single = flatten_visible_folder_rows(&folders, &HashSet::new(), "cycleb");
        assert_eq!(
            filtered_single
                .iter()
                .map(|r| (r.folder_id.0, r.depth))
                .collect::<Vec<_>>(),
            vec![(4, 0)]
        );
    }
}
