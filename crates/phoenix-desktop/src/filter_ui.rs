//! The filter bar's popovers and the state behind them: Color, Tags, Folder, Shape, Rating,
//! Types and the `+` menu that adds date, size, dimensions, duration, note and URL filters.
//!
//! One bool (`DesktopState::filter_popover_open`) still says "a filter popover is open", so
//! every place that gates on it keeps working; `FilterUi::kind` says which one. All filter
//! state lives where it always did: tag predicates in `state.filter.tags` (so the Quick
//! Switcher edits the very same list through the `tag_filter_*` methods below), everything else
//! in `state.extra` (`crate::filters::ExtraQuery`). Nothing here scans the library on the UI
//! thread: tag and folder pickers rank at most a screenful of rows from the cached vocabularies,
//! counts come from the in-RAM catalog, and the query itself runs on the query worker.

use phoenix_core::{FolderId, MediaKind, TagId, TagPredicate};
use rune::{
    Align, Color, Cx, El, PointerPress, ScrollSpec, Side, TextEdit, Transition, Tx, col, el, icon,
    row, text, text_input,
};

use crate::assets;
use crate::filters::{
    CustomColor, ExtraQuery, RatioFilter, Span, TimeFilter, TimePreset, format_duration_short,
    format_size_short, now_ms, parse_duration_ms, parse_hex_color, parse_pixels, parse_ratio,
    parse_size_bytes,
};
use crate::sidebar::format_count;
use crate::state::{ColorFilterBucket, DesktopState, OrientationFilter};
use crate::theme as ui;
use crate::theme::{
    FILTER_BAR_HEIGHT, PhoenixTheme, TOOLBAR_HEIGHT, TYPE_BODY_MEDIUM, TYPE_CONTROL,
    TYPE_CONTROL_MEDIUM, TYPE_META, TYPE_META_TABULAR, TYPE_MICRO, TYPE_MICRO_CONTROL,
    TYPE_MICRO_SEMIBOLD, rgba, tag_pill_palette,
};

/// Width of every filter popover.
pub const POPOVER_WIDTH: f32 = 312.0;
/// Top offset of a floating popover: 6 pt below the toolbar and the filter strip.
pub const POPOVER_TOP: f32 = TOOLBAR_HEIGHT + FILTER_BAR_HEIGHT + 6.0;
/// Rows of the tag and folder pickers.
const PICKER_ROWS: usize = 60;
/// Quick colours offered next to the nine named hues.
const PALETTE: [(u8, u8, u8); 16] = [
    (229, 57, 53),
    (244, 99, 36),
    (255, 167, 38),
    (253, 216, 53),
    (156, 204, 60),
    (67, 160, 71),
    (0, 150, 136),
    (38, 198, 218),
    (30, 136, 229),
    (57, 73, 171),
    (142, 36, 170),
    (216, 27, 96),
    (121, 85, 72),
    (120, 144, 156),
    (33, 33, 33),
    (245, 245, 245),
];

// ── Extra icons (the shared asset set has no calendar, ruler, link …) ───────────────────

macro_rules! svg_icon {
    ($name:ident, $id:literal, $body:literal) => {
        pub const $name: rune::Icon = rune::Icon::svg(
            $id,
            concat!(
                r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</svg>"
            ),
        );
    };
}

svg_icon!(
    CALENDAR,
    "calendar",
    r#"<rect x="4" y="5.5" width="16" height="14.5" rx="2.2"/><path d="M4 10h16M8.5 3.5v4M15.5 3.5v4"/>"#
);
svg_icon!(
    RULER,
    "ruler-size",
    r#"<rect x="3" y="8" width="18" height="8" rx="1.5"/><path d="M7 8v3M11 8v4M15 8v3M19 8v4"/>"#
);
svg_icon!(
    DIMENSIONS,
    "dimensions",
    r#"<rect x="5" y="5" width="14" height="14" rx="1.5"/><path d="M5 2.5v1.5M19 2.5v1.5M2.5 5h1.5M2.5 19h1.5"/>"#
);
svg_icon!(
    SHAPES,
    "shapes",
    r#"<rect x="3.5" y="9" width="9" height="11" rx="1.5"/><rect x="11" y="4" width="9.5" height="8" rx="1.5"/>"#
);
svg_icon!(
    TIMER,
    "timer",
    r#"<circle cx="12" cy="13.5" r="7"/><path d="M12 9.5v4l2.5 1.5M9.5 3.5h5"/>"#
);
svg_icon!(
    LINK,
    "link",
    r#"<path d="M10 14a3.5 3.5 0 0 0 5 0l3-3a3.5 3.5 0 0 0-5-5l-1 1"/><path d="M14 10a3.5 3.5 0 0 0-5 0l-3 3a3.5 3.5 0 0 0 5 5l1-1"/>"#
);
svg_icon!(
    NOTE,
    "note",
    r#"<path d="M6.5 3.5h11A1.5 1.5 0 0 1 19 5v11l-4 4.5H6.5A1.5 1.5 0 0 1 5 19V5a1.5 1.5 0 0 1 1.5-1.5Z"/><path d="M8.5 8.5h7M8.5 12h7M8.5 15.5h3"/>"#
);
svg_icon!(
    IMAGE_SEARCH,
    "image-search",
    r#"<path d="M11 4.5H6.5A1.5 1.5 0 0 0 5 6v11.5A1.5 1.5 0 0 0 6.5 19H16"/><circle cx="16.5" cy="13" r="3.6"/><path d="m19.2 15.8 2 2M5 16l3.5-3.5 2.5 2.5"/>"#
);
svg_icon!(
    PIN_TOP,
    "pin-top",
    r#"<path d="M8.5 3.5h7M10 3.5l-.6 6L6.5 13h11l-2.9-3.5-.6-6"/><path d="M12 13v7"/>"#
);
svg_icon!(
    CLIPBOARD,
    "clipboard",
    r#"<rect x="5.5" y="4.5" width="13" height="16" rx="2"/><path d="M9 4.5v-1h6v1M9 11h6M9 14.5h4"/>"#
);
svg_icon!(
    CAMERA,
    "camera-exif",
    r#"<path d="M4 8.5A2 2 0 0 1 6 6.5h2l1.4-2h5.2l1.4 2H18a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2v-8Z"/><circle cx="12" cy="12.5" r="3.2"/>"#
);

// ── State ───────────────────────────────────────────────────────────────────────────────

/// Which filter popover `filter_popover_open` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterKind {
    /// The `+` menu: further filters and the quick flags.
    #[default]
    Add,
    Color,
    Tags,
    Folder,
    Shape,
    Rating,
    Types,
    Camera,
    DateAdded,
    DateModified,
    Size,
    Dimensions,
    Duration,
    Note,
    Url,
}

impl FilterKind {
    pub fn title(self) -> &'static str {
        match self {
            FilterKind::Add => "Add filter",
            FilterKind::Color => "Color",
            FilterKind::Tags => "Tags",
            FilterKind::Folder => "Folder",
            FilterKind::Shape => "Shape",
            FilterKind::Rating => "Rating",
            FilterKind::Types => "Types",
            FilterKind::Camera => "Camera / EXIF",
            FilterKind::DateAdded => "Date added",
            FilterKind::DateModified => "Date modified",
            FilterKind::Size => "File size",
            FilterKind::Dimensions => "Dimensions",
            FilterKind::Duration => "Duration",
            FilterKind::Note => "Note",
            FilterKind::Url => "URL",
        }
    }

    /// Whether the popover is a sub-page of the `+` menu (it gets a back arrow).
    fn is_extra(self) -> bool {
        matches!(
            self,
            FilterKind::DateAdded
                | FilterKind::DateModified
                | FilterKind::Size
                | FilterKind::Dimensions
                | FilterKind::Duration
                | FilterKind::Note
                | FilterKind::Url
        )
    }
}

/// One row of the tag picker.
#[derive(Debug, Clone, PartialEq)]
pub struct TagRow {
    pub id: TagId,
    pub name: String,
    pub group: String,
    pub count: u32,
}

/// One row of the folder picker.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderRow {
    pub id: FolderId,
    pub name: String,
    /// `Parent / Grandparent` hint, empty for top-level folders.
    pub path: String,
    pub count: u32,
}

/// How a tag takes part in the filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagMark {
    Include,
    Exclude,
}

/// Cache key for [`FilterUi::tag_index`].
#[derive(Clone)]
struct TagIndexKey {
    catalog_len: usize,
    tags_rev: u64,
    usage: std::sync::Arc<std::collections::HashMap<TagId, u32>>,
    usage_len: usize,
    tag_counts_rev: u64,
    recursive_len: usize,
}

impl PartialEq for TagIndexKey {
    fn eq(&self, other: &Self) -> bool {
        self.catalog_len == other.catalog_len
            && self.tags_rev == other.tags_rev
            && self.usage_len == other.usage_len
            && self.tag_counts_rev == other.tag_counts_rev
            && self.recursive_len == other.recursive_len
            && std::sync::Arc::ptr_eq(&self.usage, &other.usage)
    }
}

impl Eq for TagIndexKey {}

/// One pre-folded, usage-annotated tag entry kept sorted by usage count descending then original
/// name ascending so per-keystroke ranking never re-folds or sorts.
#[derive(Debug, Clone)]
struct IndexedTag {
    id: TagId,
    name: String,
    lower: String,
    group: String,
    count: u32,
}

impl IndexedTag {
    fn to_row(&self) -> TagRow {
        TagRow {
            id: self.id,
            name: self.name.clone(),
            group: self.group.clone(),
            count: self.count,
        }
    }
}

/// Everything the filter popovers keep between frames.
#[derive(Clone, Default)]
pub struct FilterUi {
    pub kind: FilterKind,
    /// Tag matching when several tags are included: any of them (`true`) or all of them.
    pub tag_any: bool,
    pub tag_edit: TextEdit,
    pub tag_rows: Vec<TagRow>,
    pub folder_edit: TextEdit,
    pub folder_rows: Vec<FolderRow>,
    pub hex_edit: TextEdit,
    /// Tolerance of the next custom colour (`0..=100`).
    pub tolerance: u8,
    pub from_edit: TextEdit,
    pub to_edit: TextEdit,
    pub min_edit: TextEdit,
    pub max_edit: TextEdit,
    pub w_min_edit: TextEdit,
    pub w_max_edit: TextEdit,
    pub h_min_edit: TextEdit,
    pub h_max_edit: TextEdit,
    pub ratio_min_edit: TextEdit,
    pub ratio_max_edit: TextEdit,
    pub keyword_edit: TextEdit,
    pub exif_edits: crate::filters::ExifFilterEdits,
    /// Extension counts shown by the Types popover, cached when it opens.
    pub types: Vec<(String, u32)>,
    /// Media-kind counts `(kind, count)` cached with `types`.
    pub kinds: Vec<(MediaKind, u32)>,
    /// The open toolbar popover (search scope, image search, View & Layout), if any.
    pub menu: Option<crate::header_menus::HeaderMenu>,
    /// An image search is decoding / ranking off the UI thread.
    pub image_busy: bool,
    /// The last image-search failure or hint, shown in the image-search popover.
    pub image_note: Option<String>,
    /// The local day the relative date filters were last resolved for (see
    /// [`DesktopState::refresh_on_new_day`]).
    pub date_day: Option<i64>,
    /// The newest image-search token; a running search stops once this moves past its own.
    pub image_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The view the image-search results replaced, so clearing them goes back there.
    pub image_prev_view: Option<(crate::state::ActiveView, Option<FolderId>)>,
    /// Active-item count per tag, computed once when the tag picker opens (never per keystroke).
    pub tag_usage: std::sync::Arc<std::collections::HashMap<TagId, u32>>,
    /// The off-thread count that will replace `tag_usage`.
    pub tag_usage_job: Option<crate::state::JobSlot<std::collections::HashMap<TagId, u32>>>,
    /// Pre-folded, usage-sorted tag catalog cached across keystrokes in the tag picker.
    tag_index: Option<(TagIndexKey, std::sync::Arc<Vec<IndexedTag>>)>,
}

impl FilterUi {
    pub fn new() -> Self {
        Self {
            tolerance: 35,
            ..Self::default()
        }
    }
}

/// Builds the tag predicates of a tag filter: an optional `Untagged`, the included tags (one
/// `AnyOf` in "any" mode with two or more non-exact tags, else one `Has`/`HasExact` each) and one
/// `Not`/`NotExact` per excluded tag. The one builder behind the filter bar, the Quick Switcher
/// and Smart Folders.
pub fn tag_predicates_with_exact(
    includes: Vec<TagId>,
    exact_includes: &std::collections::HashSet<TagId>,
    excludes: Vec<TagId>,
    exact_excludes: &std::collections::HashSet<TagId>,
    any: bool,
    untagged: bool,
) -> Vec<TagPredicate> {
    let mut preds = Vec::new();
    if untagged {
        preds.push(TagPredicate::Untagged);
    }
    if any && includes.len() >= 2 && exact_includes.is_empty() {
        preds.push(TagPredicate::AnyOf(includes));
    } else {
        preds.extend(includes.into_iter().map(|id| {
            if exact_includes.contains(&id) {
                TagPredicate::HasExact(id)
            } else {
                TagPredicate::Has(id)
            }
        }));
    }
    preds.extend(excludes.into_iter().map(|id| {
        if exact_excludes.contains(&id) {
            TagPredicate::NotExact(id)
        } else {
            TagPredicate::Not(id)
        }
    }));
    preds
}

impl DesktopState {
    /// Re-runs the query after a filter changed (scroll back to the top, snapshot on the
    /// query worker).
    pub fn apply_filter_change(&mut self) {
        self.refresh_live_query();
    }

    // ── Tag filter: the one shared home is `self.filter.tags` ──────────────────────────────

    /// The tags included and excluded by the current filter, and whether the includes combine
    /// with "any" (`AnyOf`) rather than "all".
    pub fn tag_filter_parts(&self) -> (Vec<TagId>, Vec<TagId>, bool) {
        let mut includes: Vec<TagId> = Vec::new();
        let mut excludes: Vec<TagId> = Vec::new();
        let mut any_groups = 0usize;
        let mut all_tags = 0usize;
        for pred in &self.filter.tags {
            match pred {
                TagPredicate::Has(id) | TagPredicate::HasExact(id) => {
                    includes.push(*id);
                    all_tags += 1;
                }
                TagPredicate::AllOf(ids) => {
                    includes.extend(ids.iter().copied());
                    all_tags += ids.len();
                }
                TagPredicate::AnyOf(ids) => {
                    includes.extend(ids.iter().copied());
                    any_groups += 1;
                }
                TagPredicate::Not(id) | TagPredicate::NotExact(id) => excludes.push(*id),
                TagPredicate::Untagged => {}
            }
        }
        // "Any" only when the includes really are one any-of group. A mix of an any-of group
        // with required tags (`Has(a)` and `AnyOf(b, c)`) is not "any of a, b, c": reading it
        // as such would silently loosen the filter the next time it is rebuilt from these parts.
        // Exact-match included tags (`HasExact`) cannot join `AnyOf`, so they always stay in All.
        let has_exact_include = self
            .filter
            .tags
            .iter()
            .any(|p| matches!(p, TagPredicate::HasExact(_)));
        let mut any = any_groups == 1 && all_tags == 0;
        if includes.len() < 2 && !has_exact_include {
            any = self.filter_ui.tag_any;
        }
        (includes, excludes, any)
    }

    /// A tag filter that is not one all-of or one any-of group: required tags next to an any-of
    /// group (`Has(a)` and `AnyOf(b, c)`), or several any-of groups. The include / exclude lists
    /// of the filter bar cannot say that, so edits to such a filter change only the predicate
    /// they name instead of rebuilding (and silently tightening or loosening) all of them.
    pub fn tag_filter_is_mixed(&self) -> bool {
        let any_groups = self
            .filter
            .tags
            .iter()
            .filter(|p| matches!(p, TagPredicate::AnyOf(_)))
            .count();
        let required = self.filter.tags.iter().any(|p| {
            matches!(
                p,
                TagPredicate::Has(_) | TagPredicate::HasExact(_) | TagPredicate::AllOf(_)
            )
        });
        any_groups >= 2 || (any_groups == 1 && required)
    }

    /// Takes `id` out of every include predicate, leaving each other predicate as it was.
    fn tag_filter_drop_include(&mut self, id: TagId) {
        let mut kept = Vec::with_capacity(self.filter.tags.len());
        for pred in std::mem::take(&mut self.filter.tags) {
            match pred {
                TagPredicate::Has(t) | TagPredicate::HasExact(t) if t == id => {}
                TagPredicate::AllOf(mut ids) => {
                    ids.retain(|t| *t != id);
                    match ids.len() {
                        0 => {}
                        1 => kept.push(TagPredicate::Has(ids[0])),
                        _ => kept.push(TagPredicate::AllOf(ids)),
                    }
                }
                TagPredicate::AnyOf(mut ids) => {
                    ids.retain(|t| *t != id);
                    match ids.len() {
                        0 => {}
                        1 => kept.push(TagPredicate::Has(ids[0])),
                        _ => kept.push(TagPredicate::AnyOf(ids)),
                    }
                }
                other => kept.push(other),
            }
        }
        self.filter.tags = kept;
    }

    /// Exact-match include and exclude tag sets currently in `self.filter.tags`.
    pub fn tag_filter_exact_sets(
        &self,
    ) -> (
        std::collections::HashSet<TagId>,
        std::collections::HashSet<TagId>,
    ) {
        let mut exact_includes = std::collections::HashSet::new();
        let mut exact_excludes = std::collections::HashSet::new();
        for pred in &self.filter.tags {
            match pred {
                TagPredicate::HasExact(id) => {
                    exact_includes.insert(*id);
                }
                TagPredicate::NotExact(id) => {
                    exact_excludes.insert(*id);
                }
                _ => {}
            }
        }
        (exact_includes, exact_excludes)
    }

    /// Rebuilds `filter.tags` from include / exclude lists (keeps `Untagged` and exact-match flags).
    fn set_tag_filter_parts(&mut self, includes: Vec<TagId>, excludes: Vec<TagId>, any: bool) {
        let (exact_includes, exact_excludes) = self.tag_filter_exact_sets();
        self.set_tag_filter_parts_with_exact(
            includes,
            &exact_includes,
            excludes,
            &exact_excludes,
            any,
        );
    }

    fn set_tag_filter_parts_with_exact(
        &mut self,
        includes: Vec<TagId>,
        exact_includes: &std::collections::HashSet<TagId>,
        excludes: Vec<TagId>,
        exact_excludes: &std::collections::HashSet<TagId>,
        any: bool,
    ) {
        let effective_any = any && exact_includes.is_empty();
        self.filter_ui.tag_any = effective_any;
        let untagged = self
            .filter
            .tags
            .iter()
            .any(|pred| matches!(pred, TagPredicate::Untagged));
        self.filter.tags = tag_predicates_with_exact(
            includes,
            exact_includes,
            excludes,
            exact_excludes,
            effective_any,
            untagged,
        );
        self.apply_filter_change();
    }

    /// How `id` currently takes part in the tag filter.
    pub fn tag_filter_mark(&self, id: TagId) -> Option<TagMark> {
        let (includes, excludes, _) = self.tag_filter_parts();
        if includes.contains(&id) {
            Some(TagMark::Include)
        } else if excludes.contains(&id) {
            Some(TagMark::Exclude)
        } else {
            None
        }
    }

    /// Includes `id` (or removes it when it already is included). An excluded tag becomes
    /// included.
    pub fn tag_filter_toggle_include(&mut self, id: TagId) {
        if self.tag_filter_is_mixed() {
            let included = self.tag_filter_parts().0.contains(&id);
            let was_exact_exclude = self.filter.tags.contains(&TagPredicate::NotExact(id));
            self.filter.tags.retain(
                |p| !matches!(p, TagPredicate::Not(t) | TagPredicate::NotExact(t) if *t == id),
            );
            if included {
                self.tag_filter_drop_include(id);
            } else if was_exact_exclude {
                self.filter.tags.push(TagPredicate::HasExact(id));
            } else {
                self.filter.tags.push(TagPredicate::Has(id));
            }
            self.apply_filter_change();
            return;
        }
        let (mut includes, mut excludes, any) = self.tag_filter_parts();
        let (mut exact_includes, mut exact_excludes) = self.tag_filter_exact_sets();
        let was_exact_exclude = exact_excludes.remove(&id);
        excludes.retain(|t| *t != id);
        if let Some(pos) = includes.iter().position(|t| *t == id) {
            includes.remove(pos);
            exact_includes.remove(&id);
        } else {
            includes.push(id);
            if was_exact_exclude {
                exact_includes.insert(id);
            }
        }
        self.set_tag_filter_parts_with_exact(
            includes,
            &exact_includes,
            excludes,
            &exact_excludes,
            any,
        );
    }

    /// Excludes `id` (or removes it when it already is excluded). An included tag becomes
    /// excluded.
    pub fn tag_filter_toggle_exclude(&mut self, id: TagId) {
        if self.tag_filter_is_mixed() {
            let was_exact_include = self.filter.tags.contains(&TagPredicate::HasExact(id));
            self.tag_filter_drop_include(id);
            if let Some(pos) = self.filter.tags.iter().position(
                |p| matches!(p, TagPredicate::Not(t) | TagPredicate::NotExact(t) if *t == id),
            ) {
                self.filter.tags.remove(pos);
            } else if was_exact_include {
                self.filter.tags.push(TagPredicate::NotExact(id));
            } else {
                self.filter.tags.push(TagPredicate::Not(id));
            }
            self.apply_filter_change();
            return;
        }
        let (mut includes, mut excludes, any) = self.tag_filter_parts();
        let (mut exact_includes, mut exact_excludes) = self.tag_filter_exact_sets();
        let was_exact_include = exact_includes.remove(&id);
        includes.retain(|t| *t != id);
        if let Some(pos) = excludes.iter().position(|t| *t == id) {
            excludes.remove(pos);
            exact_excludes.remove(&id);
        } else {
            excludes.push(id);
            if was_exact_include {
                exact_excludes.insert(id);
            }
        }
        self.set_tag_filter_parts_with_exact(
            includes,
            &exact_includes,
            excludes,
            &exact_excludes,
            any,
        );
    }

    /// Switches an active tag between recursive (`Include children`) and exact (`Exact only`)
    /// matching in place. If `id` is not yet in the filter, adds it as an exact-match include.
    pub fn tag_filter_toggle_exact(&mut self, id: TagId) {
        if self.tag_filter_is_mixed() {
            let mut toggled = false;
            for pred in &mut self.filter.tags {
                match pred {
                    TagPredicate::Has(t) if *t == id => {
                        *pred = TagPredicate::HasExact(id);
                        toggled = true;
                    }
                    TagPredicate::HasExact(t) if *t == id => {
                        *pred = TagPredicate::Has(id);
                        toggled = true;
                    }
                    TagPredicate::Not(t) if *t == id => {
                        *pred = TagPredicate::NotExact(id);
                        toggled = true;
                    }
                    TagPredicate::NotExact(t) if *t == id => {
                        *pred = TagPredicate::Not(id);
                        toggled = true;
                    }
                    _ => {}
                }
            }
            if !toggled {
                if self.tag_filter_parts().0.contains(&id) {
                    self.tag_filter_drop_include(id);
                }
                self.filter.tags.push(TagPredicate::HasExact(id));
            }
            self.apply_filter_change();
            return;
        }
        let (mut includes, excludes, any) = self.tag_filter_parts();
        let (mut exact_includes, mut exact_excludes) = self.tag_filter_exact_sets();
        if includes.contains(&id) {
            if !exact_includes.remove(&id) {
                exact_includes.insert(id);
            }
        } else if excludes.contains(&id) {
            if !exact_excludes.remove(&id) {
                exact_excludes.insert(id);
            }
        } else {
            includes.push(id);
            exact_includes.insert(id);
        }
        self.set_tag_filter_parts_with_exact(
            includes,
            &exact_includes,
            excludes,
            &exact_excludes,
            any,
        );
    }

    /// Switches how several included tags combine (any / all).
    pub fn tag_filter_set_any(&mut self, any: bool) {
        if self.tag_filter_is_mixed() {
            // Flattening would turn "a and (b or c)" into plain any / all of a, b, c.
            self.status_toast = Some(
                "This tag filter mixes required and any-of tags: remove tags one by one, or clear it to switch between any and all"
                    .to_string(),
            );
            return;
        }
        if any && !self.tag_filter_exact_sets().0.is_empty() {
            self.filter_ui.tag_any = false;
            self.status_toast = Some(
                "Exact-match tags only support All mode — remove exact tags to switch to Any"
                    .to_string(),
            );
            return;
        }
        let (includes, excludes, _) = self.tag_filter_parts();
        self.set_tag_filter_parts(includes, excludes, any);
    }

    /// Drops every tag predicate.
    pub fn tag_filter_clear(&mut self) {
        self.filter.tags.clear();
        self.apply_filter_change();
    }

    // ── Pickers ────────────────────────────────────────────────────────────────────────────

    /// Opens filter popover `kind` under `anchor` (a toolbar key) and seeds its inputs from the
    /// active filters. A second press on the same chip closes it.
    pub fn open_filter_popover(&mut self, kind: FilterKind, anchor: &str) {
        if self.filter_popover_open
            && self.filter_ui.kind == kind
            && self.filter_popover_anchor.as_deref() == Some(anchor)
        {
            self.filter_popover_open = false;
            return;
        }
        self.filter_popover_anchor = Some(anchor.to_string());
        self.filter_popover_open = true;
        self.filter_ui.menu = None;
        self.show_filter_page(kind);
    }

    /// Switches the open popover to `kind` without moving it.
    pub fn show_filter_page(&mut self, kind: FilterKind) {
        self.filter_ui.kind = kind;
        let extra = self.extra.clone();
        {
            let ui = &mut self.filter_ui;
            ui.keyword_edit = TextEdit::default();
            ui.from_edit = TextEdit::default();
            ui.to_edit = TextEdit::default();
            ui.min_edit = TextEdit::default();
            ui.max_edit = TextEdit::default();
            let number =
                |v: Option<u32>| v.map(|v| TextEdit::new(v.to_string())).unwrap_or_default();
            let ratio = |v: Option<f32>| {
                v.map(|v| TextEdit::new(format!("{v:.2}")))
                    .unwrap_or_default()
            };
            match kind {
                FilterKind::DateAdded | FilterKind::DateModified => {
                    let t = if kind == FilterKind::DateAdded {
                        extra.added
                    } else {
                        extra.modified
                    };
                    if let Some(t) = t.filter(|t| t.preset == TimePreset::Custom) {
                        if let Some(from) = t.from_ms {
                            ui.from_edit = TextEdit::new(crate::filters::format_date_ms(from));
                        }
                        if let Some(to) = t.to_ms {
                            ui.to_edit = TextEdit::new(crate::filters::format_date_ms(to - 1));
                        }
                    }
                }
                FilterKind::Size => {
                    if let Some(v) = extra.size_bytes.min {
                        ui.min_edit = TextEdit::new(format_size_short(v));
                    }
                    if let Some(v) = extra.size_bytes.max {
                        ui.max_edit = TextEdit::new(format_size_short(v));
                    }
                }
                FilterKind::Dimensions => {
                    ui.w_min_edit = number(extra.width.min);
                    ui.w_max_edit = number(extra.width.max);
                    ui.h_min_edit = number(extra.height.min);
                    ui.h_max_edit = number(extra.height.max);
                }
                FilterKind::Duration => {
                    if let Some(v) = extra.duration_ms.min {
                        ui.min_edit = TextEdit::new(format_duration_short(v));
                    }
                    if let Some(v) = extra.duration_ms.max {
                        ui.max_edit = TextEdit::new(format_duration_short(v));
                    }
                }
                FilterKind::Shape => {
                    ui.ratio_min_edit = ratio(extra.ratio.and_then(|r| r.min));
                    ui.ratio_max_edit = ratio(extra.ratio.and_then(|r| r.max));
                }
                FilterKind::Url => ui.keyword_edit = TextEdit::new(&extra.url_text),
                FilterKind::Note => ui.keyword_edit = TextEdit::new(&extra.note_text),
                FilterKind::Camera => {
                    ui.exif_edits = crate::filters::ExifFilterEdits::from_filter(&extra.exif);
                }
                FilterKind::Color => {
                    ui.hex_edit = extra
                        .custom_color
                        .map(|c| TextEdit::new(c.hex()))
                        .unwrap_or_default();
                    if let Some(c) = extra.custom_color {
                        ui.tolerance = c.tolerance;
                    }
                }
                FilterKind::Tags => ui.tag_edit = TextEdit::default(),
                FilterKind::Folder => ui.folder_edit = TextEdit::default(),
                FilterKind::Types | FilterKind::Add | FilterKind::Rating => {}
            }
        }
        match kind {
            FilterKind::Tags => {
                self.load_tag_usage();
                self.refresh_filter_tag_rows();
            }
            FilterKind::Folder => self.refresh_filter_folder_rows(),
            FilterKind::Types => self.refresh_filter_types(),
            _ => {}
        }
    }

    /// Counts the active items of every tag once, for the tag picker. The count runs on a worker
    /// thread (it walks ~12k bitmaps) and lands through [`Self::drain_tag_usage`]; until then the
    /// picker shows the previous counts. Without a window waker (tests) it runs inline.
    pub fn load_tag_usage(&mut self) {
        use std::collections::HashMap;
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let count = move || -> Option<HashMap<TagId, u32>> {
            lib.with_fresh_catalog(|cat| {
                let source = if !cat.by_tag_recursive.is_empty() {
                    &cat.by_tag_recursive
                } else {
                    &cat.by_tag
                };
                source
                    .iter()
                    .map(|(id, bm)| (*id, bm.intersection_len(&cat.active) as u32))
                    .collect()
            })
        };
        match self.waker.clone() {
            Some(waker) => {
                let slot: crate::state::JobSlot<HashMap<TagId, u32>> =
                    std::sync::Arc::new(std::sync::Mutex::new(None));
                self.filter_ui.tag_usage_job = Some(std::sync::Arc::clone(&slot));
                let spawned = std::thread::Builder::new()
                    .name("suzaku-tag-usage".to_string())
                    .spawn(move || {
                        if let Some(usage) = count()
                            && let Ok(mut guard) = slot.lock()
                        {
                            *guard = Some(usage);
                        }
                        waker();
                    });
                if spawned.is_err() {
                    self.filter_ui.tag_usage_job = None;
                }
            }
            None => {
                if let Some(usage) = count() {
                    self.filter_ui.tag_usage = std::sync::Arc::new(usage);
                }
            }
        }
    }

    /// Applies a finished tag-usage count (call from the poll hook). `true` when it landed.
    pub fn drain_tag_usage(&mut self) -> bool {
        let Some(slot) = self.filter_ui.tag_usage_job.clone() else {
            return false;
        };
        let Some(usage) = slot.lock().ok().and_then(|mut g| g.take()) else {
            return false;
        };
        self.filter_ui.tag_usage_job = None;
        self.filter_ui.tag_usage = std::sync::Arc::new(usage);
        if self.filter_popover_open && self.filter_ui.kind == FilterKind::Tags {
            self.refresh_filter_tag_rows();
        }
        true
    }

    fn tag_index_key(&self) -> TagIndexKey {
        TagIndexKey {
            catalog_len: self.tag_catalog.len(),
            tags_rev: self.tags_browser_rev,
            usage: std::sync::Arc::clone(&self.filter_ui.tag_usage),
            usage_len: self.filter_ui.tag_usage.len(),
            tag_counts_rev: self.tag_counts_rev,
            recursive_len: self.tag_recursive_counts.len(),
        }
    }

    fn ensure_tag_index(&mut self) -> std::sync::Arc<Vec<IndexedTag>> {
        let key = self.tag_index_key();
        if let Some((cached_key, index)) = &self.filter_ui.tag_index
            && *cached_key == key
        {
            return std::sync::Arc::clone(index);
        }
        let usage = &self.filter_ui.tag_usage;
        let recursive = &self.tag_recursive_counts;
        let use_recursive = !recursive.is_empty();
        let mut indexed: Vec<IndexedTag> = self
            .tag_catalog
            .iter()
            .map(|(&id, info)| IndexedTag {
                id,
                name: info.name.clone(),
                lower: info.name.to_lowercase(),
                group: info.group.clone(),
                count: if use_recursive {
                    recursive.get(&id).copied().unwrap_or(0)
                } else {
                    usage.get(&id).copied().unwrap_or(0)
                },
            })
            .collect();
        indexed.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.0.cmp(&b.id.0))
        });
        let index = std::sync::Arc::new(indexed);
        self.filter_ui.tag_index = Some((key, std::sync::Arc::clone(&index)));
        index
    }

    /// Ranks the tag picker: matching names (exact, prefix, word start, substring), or the most
    /// used tags while the search box is empty. At most [`PICKER_ROWS`] rows. The counts are the
    /// ones cached when the picker opened ([`Self::load_tag_usage`]): typing never recounts, and
    /// the pre-folded, usage-sorted catalog is cached across keystrokes so typing does a single
    /// linear 4-tier bucketed pass with no sorting or lowercase allocations.
    pub fn refresh_filter_tag_rows(&mut self) {
        let index = self.ensure_tag_index();
        let needle = self.filter_ui.tag_edit.text.trim().to_lowercase();
        if needle.is_empty() {
            self.filter_ui.tag_rows = index
                .iter()
                .take(PICKER_ROWS)
                .map(IndexedTag::to_row)
                .collect();
            return;
        }
        // 0 = Exact, 1 = Prefix, 2 = WordStart, 3 = Substring.
        // `index` is pre-sorted by usage count desc then original name asc, so the first
        // `PICKER_ROWS` matches in each tier are already its best.
        let mut buckets: [Vec<&IndexedTag>; 4] = Default::default();
        for tag in index.iter() {
            if buckets[0].len() + buckets[1].len() >= PICKER_ROWS {
                // Only an exact match can still enter the top `PICKER_ROWS`.
                if tag.lower == needle {
                    buckets[0].push(tag);
                    if buckets[0].len() == PICKER_ROWS {
                        break;
                    }
                }
                continue;
            }
            let Some(pos) = tag.lower.find(&needle) else {
                continue;
            };
            let tier = if tag.lower == needle {
                0
            } else if pos == 0 {
                1
            } else if tag
                .lower
                .as_bytes()
                .get(pos.saturating_sub(1))
                .is_some_and(|b| matches!(b, b' ' | b'_' | b'-' | b':'))
            {
                2
            } else {
                3
            };
            let bucket = &mut buckets[tier];
            if bucket.len() < PICKER_ROWS {
                bucket.push(tag);
                if tier == 0 && bucket.len() == PICKER_ROWS {
                    break;
                }
            }
        }
        self.filter_ui.tag_rows = buckets
            .into_iter()
            .flatten()
            .take(PICKER_ROWS)
            .map(IndexedTag::to_row)
            .collect();
    }

    /// Ranks the folder picker: name matches (exact > prefix > substring, pinned first), or the
    /// biggest top-level folders while the search box is empty.
    pub fn refresh_filter_folder_rows(&mut self) {
        let needle = self.filter_ui.folder_edit.text.trim().to_lowercase();
        let mut scored: Vec<(i64, usize)> = Vec::new();
        for (idx, folder) in self.folders.iter().enumerate() {
            let pinned = if folder.pinned { 50 } else { 0 };
            if needle.is_empty() {
                if folder.parent_id.is_none() {
                    scored.push((i64::from(folder.item_count) + pinned, idx));
                }
                continue;
            }
            let lower = folder.name.to_lowercase();
            let Some(pos) = lower.find(&needle) else {
                continue;
            };
            let base: i64 = if lower == needle {
                1_000_000
            } else if pos == 0 {
                700_000
            } else {
                200_000
            };
            scored.push((
                base + i64::from(folder.item_count.min(99_999)) + pinned,
                idx,
            ));
        }
        if scored.len() > PICKER_ROWS * 4 {
            scored.select_nth_unstable_by(PICKER_ROWS, |a, b| b.0.cmp(&a.0));
            scored.truncate(PICKER_ROWS);
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| self.folders[a.1].name.cmp(&self.folders[b.1].name))
        });
        scored.truncate(PICKER_ROWS);
        self.filter_ui.folder_rows = scored
            .into_iter()
            .map(|(_, idx)| {
                let folder = &self.folders[idx];
                FolderRow {
                    id: folder.id,
                    name: folder.name.clone(),
                    path: self.folder_path_hint(folder.parent_id),
                    count: folder.item_count,
                }
            })
            .collect();
    }

    /// `Parent / Grandparent` for a folder's ancestors (at most three levels, nearest first).
    fn folder_path_hint(&self, parent: Option<FolderId>) -> String {
        let mut names: Vec<String> = Vec::new();
        let mut cursor = parent;
        while let Some(id) = cursor {
            if names.len() >= 3 {
                names.push("…".to_string());
                break;
            }
            let Some(folder) = self.folder(id) else {
                break;
            };
            names.push(folder.name.clone());
            cursor = folder.parent_id;
        }
        names.join(" / ")
    }

    /// Caches the extension and media-kind counts for the Types popover (in-RAM catalog),
    /// excluding items in currently locked folders.
    pub fn refresh_filter_types(&mut self) {
        let locked_folders = self.locked_folder_ids_set();
        let (types, kinds) = self
            .live_library
            .as_ref()
            .and_then(|lib| {
                lib.with_fresh_catalog(|cat| {
                    let visible = cat.visible_active(&locked_folders);
                    let kinds = [
                        MediaKind::Image,
                        MediaKind::Video,
                        MediaKind::AnimatedImage,
                        MediaKind::Other,
                    ]
                    .into_iter()
                    .map(|k| {
                        let n = cat
                            .by_kind
                            .get(&k)
                            .map_or(0, |bm| bm.intersection_len(&visible) as u32);
                        (k, n)
                    })
                    .collect::<Vec<_>>();
                    (cat.list_extensions_excluding(&locked_folders), kinds)
                })
            })
            .unwrap_or_else(|| {
                let mut counts: std::collections::BTreeMap<String, u32> = Default::default();
                for ext in ["jpg", "png", "gif", "webp", "mp4", "mov", "pdf"] {
                    counts.insert(ext.to_string(), 0);
                }
                (
                    counts.into_iter().collect(),
                    [
                        MediaKind::Image,
                        MediaKind::Video,
                        MediaKind::AnimatedImage,
                        MediaKind::Other,
                    ]
                    .into_iter()
                    .map(|k| (k, 0))
                    .collect(),
                )
            });
        self.filter_ui.types = types.into_iter().take(60).collect();
        self.filter_ui.kinds = kinds;
    }

    // ── Applying edits ─────────────────────────────────────────────────────────────────────

    fn set_extra(&mut self, edit: impl FnOnce(&mut ExtraQuery)) {
        edit(&mut self.extra);
        self.apply_filter_change();
    }

    /// Reads the size inputs into the filter (blank = unbounded; an unparsable entry keeps the
    /// previous value until it parses).
    fn apply_size_edits(&mut self) {
        let min_t = self.filter_ui.min_edit.text.trim().to_string();
        let max_t = self.filter_ui.max_edit.text.trim().to_string();
        let min = if min_t.is_empty() {
            Some(None)
        } else {
            parse_size_bytes(&min_t).map(Some)
        };
        let max = if max_t.is_empty() {
            Some(None)
        } else {
            parse_size_bytes(&max_t).map(Some)
        };
        if let (Some(min), Some(max)) = (min, max) {
            self.set_extra(|e| e.size_bytes = Span { min, max });
        }
    }

    fn apply_dimension_edits(&mut self) {
        let get = |t: &TextEdit| -> Option<Option<u32>> {
            let s = t.text.trim();
            if s.is_empty() {
                Some(None)
            } else {
                parse_pixels(s).map(Some)
            }
        };
        let ui = &self.filter_ui;
        let (wmin, wmax, hmin, hmax) = (
            get(&ui.w_min_edit),
            get(&ui.w_max_edit),
            get(&ui.h_min_edit),
            get(&ui.h_max_edit),
        );
        if let (Some(wmin), Some(wmax), Some(hmin), Some(hmax)) = (wmin, wmax, hmin, hmax) {
            self.set_extra(|e| {
                e.width = Span {
                    min: wmin,
                    max: wmax,
                };
                e.height = Span {
                    min: hmin,
                    max: hmax,
                };
            });
        }
    }

    fn apply_duration_edits(&mut self) {
        let get = |t: &TextEdit| -> Option<Option<u64>> {
            let s = t.text.trim();
            if s.is_empty() {
                Some(None)
            } else {
                parse_duration_ms(s).map(Some)
            }
        };
        let (min, max) = (get(&self.filter_ui.min_edit), get(&self.filter_ui.max_edit));
        if let (Some(min), Some(max)) = (min, max) {
            self.set_extra(|e| e.duration_ms = Span { min, max });
        }
    }

    fn apply_ratio_edits(&mut self) {
        let get = |t: &TextEdit| -> Option<Option<f32>> {
            let s = t.text.trim();
            if s.is_empty() {
                Some(None)
            } else {
                parse_ratio(s).map(Some)
            }
        };
        let (min, max) = (
            get(&self.filter_ui.ratio_min_edit),
            get(&self.filter_ui.ratio_max_edit),
        );
        if let (Some(min), Some(max)) = (min, max) {
            self.orientation_filter = None;
            self.set_extra(|e| {
                e.ratio = (min.is_some() || max.is_some()).then_some(RatioFilter { min, max });
            });
        }
    }

    /// Applies the Camera / EXIF popover text fields into `self.extra.exif`.
    pub fn apply_exif_edits(&mut self) {
        let next = self.filter_ui.exif_edits.to_filter();
        self.set_extra(|e| e.exif = next);
    }

    /// Re-runs the query when local midnight passed while a relative date filter ("Today",
    /// "Last 7 days") is active, so a tray-resident window never keeps yesterday's results.
    pub fn refresh_on_new_day(&mut self) -> bool {
        if !self.extra.has_relative_dates() {
            self.filter_ui.date_day = None;
            return false;
        }
        let today = crate::filters::today_key(now_ms());
        match self.filter_ui.date_day.replace(today) {
            Some(prev) if prev != today => {
                self.refresh_live_query();
                true
            }
            _ => false,
        }
    }

    fn apply_date_edits(&mut self, which: FilterKind) {
        let from = self.filter_ui.from_edit.text.clone();
        let to = self.filter_ui.to_edit.text.clone();
        if from.trim().is_empty() && to.trim().is_empty() {
            self.set_date_filter(which, None);
        } else if let Some(t) = TimeFilter::custom(&from, &to) {
            self.set_date_filter(which, Some(t));
        }
    }

    pub fn set_date_filter(&mut self, which: FilterKind, value: Option<TimeFilter>) {
        self.set_extra(|e| {
            if which == FilterKind::DateAdded {
                e.added = value;
            } else {
                e.modified = value;
            }
        });
    }

    /// Sets (or with `None` clears) the custom colour filter, dropping the named-hue filters.
    pub fn set_custom_color(&mut self, color: Option<CustomColor>) {
        self.active_color_filter = None;
        self.filter.oklab_bins.clear();
        if let Some(c) = color {
            self.filter_ui.tolerance = c.tolerance;
            self.filter_ui.hex_edit = TextEdit::new(c.hex());
        }
        self.set_extra(|e| e.custom_color = color);
    }

    fn apply_hex_edit(&mut self) {
        let hex = self.filter_ui.hex_edit.text.clone();
        if let Some((r, g, b)) = parse_hex_color(&hex) {
            let tolerance = self.filter_ui.tolerance;
            let next = CustomColor { r, g, b, tolerance };
            if self.extra.custom_color != Some(next) {
                self.active_color_filter = None;
                self.filter.oklab_bins.clear();
                self.set_extra(|e| e.custom_color = Some(next));
            }
        }
    }

    /// Steps the colour tolerance by `delta` percentage points (re-applies an active colour).
    pub fn step_color_tolerance(&mut self, delta: i32) {
        let next = (i32::from(self.filter_ui.tolerance) + delta).clamp(0, 100) as u8;
        self.filter_ui.tolerance = next;
        if let Some(c) = self.extra.custom_color {
            self.set_extra(|e| {
                e.custom_color = Some(CustomColor {
                    tolerance: next,
                    ..c
                })
            });
        }
    }

    /// Toggles `id` in the folder filter.
    pub fn toggle_filter_folder(&mut self, id: FolderId) {
        self.set_extra(|e| {
            if let Some(pos) = e.folders.iter().position(|f| *f == id) {
                e.folders.remove(pos);
            } else {
                e.folders.push(id);
            }
        });
    }

    /// Toggles one exact star rating (`0` = unrated) in the rating filter.
    pub fn toggle_filter_rating(&mut self, stars: u8) {
        self.set_extra(|e| e.rating_set ^= 1 << stars.min(5));
    }

    /// Toggles a whole media kind in the type filter.
    pub fn toggle_filter_kind(&mut self, kind: MediaKind) {
        if let Some(pos) = self.filter.kinds.iter().position(|k| *k == kind) {
            self.filter.kinds.remove(pos);
        } else {
            self.filter.kinds.push(kind);
        }
        self.apply_filter_change();
    }

    /// Toggles a file extension in the type filter.
    pub fn toggle_filter_extension(&mut self, ext: &str) {
        if let Some(pos) = self
            .filter
            .extensions
            .iter()
            .position(|e| e.eq_ignore_ascii_case(ext))
        {
            self.filter.extensions.remove(pos);
        } else {
            self.filter.extensions.push(ext.to_string());
        }
        self.apply_filter_change();
    }
}

// ── Popover chrome ──────────────────────────────────────────────────────────────────────

fn shadow_color(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(0, 0, 0, 0.30)
    } else {
        rgba(15, 23, 42, 0.12)
    }
}

fn hover_fill(theme: &PhoenixTheme) -> Color {
    theme.hover
}

/// The anchored (or, with the bar hidden, floating) glass panel every filter popover uses.
fn panel(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    let (window_w, window_h) = cx.window_size();
    let top = POPOVER_TOP;
    let max_height = (window_h - top - 20.0).max(180.0);
    let panel = col()
        .key("filter-popover")
        .w(POPOVER_WIDTH)
        .max_w(POPOVER_WIDTH)
        .max_h(max_height)
        .padding(ui::PAD_PANEL)
        .gap(10.0)
        .fill(theme.menu_surface())
        .backdrop_blur(22.0)
        .border_gradient(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(0, 0, 0, 0.08)
            },
            theme.border,
        )
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_PANEL)
        .shadow(12.0, 32.0, shadow_color(theme))
        .on_escape(|s: &mut DesktopState, _tx| {
            s.filter_popover_open = false;
        });
    match state
        .filter_popover_anchor
        .as_deref()
        .filter(|_| state.filter_bar_open)
    {
        Some(anchor) if !anchor.is_empty() => panel
            .anchored_fit(anchor.to_string(), Side::Bottom, Align::Start, 6.0)
            .modal(true, |s: &mut DesktopState| {
                s.filter_popover_open = false;
            })
            .transition(Transition::opacity())
            .transition_motion(ui::APPEAR, ui::DISMISS),
        _ => {
            let left = (window_w - POPOVER_WIDTH - 16.0).max(16.0);
            panel.absolute(left, top).raise()
        }
    }
}

fn header(kind: FilterKind, theme: &PhoenixTheme) -> El {
    let mut bar = row()
        .key("filter-header")
        .w_full()
        .h(24.0)
        .gap(ui::GAP_INLINE)
        .center_y();
    if kind.is_extra() {
        bar = bar.child(
            el().key("filter-back")
                .role("button")
                .label("Back to filter menu")
                .focusable(true)
                .size(22.0, 22.0)
                .radius(5.0)
                .center()
                .hover_fill(hover_fill(theme))
                .focus_ring(2.0, 1.0, theme.selection)
                .child(icon(&assets::ARROW_LEFT, ui::ICON_INLINE).color(theme.text_secondary))
                .on_press(|s: &mut DesktopState| s.show_filter_page(FilterKind::Add)),
        );
    }
    bar.child(
        text(kind.title())
            .font(TYPE_BODY_MEDIUM)
            .color(theme.text_primary),
    )
    .child(el().grow(1.0))
    .child(
        el().key("filter-close")
            .role("button")
            .label("Close filters")
            .focusable(true)
            .size(22.0, 22.0)
            .radius(5.0)
            .center()
            .hover_fill(hover_fill(theme))
            .focus_ring(2.0, 1.0, theme.selection)
            .child(icon(&assets::X_MARK, ui::ICON_INLINE).color(theme.text_tertiary))
            .on_press(|s: &mut DesktopState| s.filter_popover_open = false),
    )
}

fn section(label: &str, theme: &PhoenixTheme) -> El {
    text(label.to_string())
        .font(TYPE_MICRO_SEMIBOLD)
        .color(theme.text_tertiary)
}

/// A small selectable pill (`role` = `radio` / `checkbox` / `switch`).
fn pill(key: String, label: &str, on: bool, role: &'static str, theme: &PhoenixTheme) -> El {
    el().key(key)
        .role(role)
        .label(label.to_string())
        .focusable(true)
        .checked(on)
        .h(24.0)
        .px(8.0)
        .center()
        .fill(if on {
            theme.accent.alpha(0.16)
        } else {
            theme.ctl
        })
        .hover_fill(if on {
            theme.accent.alpha(0.16)
        } else {
            theme.ctl_strong
        })
        .border(
            1.0,
            if on {
                theme.accent.alpha(0.35)
            } else {
                theme.border
            },
        )
        .radius(5.0)
        .press_scale(0.97)
        .focus_ring(2.0, 1.0, theme.selection)
        .child(
            text(label.to_string())
                .font(TYPE_MICRO_CONTROL)
                .color(if on {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }),
        )
}

/// A full-width picker row: leading glyph, label, optional detail, trailing count / mark.
fn list_row(key: String, label: &str, on: bool, theme: &PhoenixTheme) -> El {
    row()
        .key(key)
        .w_full()
        .h(30.0)
        .px(8.0)
        .gap(ui::GAP_ROW)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center_y()
        .role("button")
        .label(label.to_string())
        .focusable(true)
        .checked(on)
        .press_scale(0.98)
        .fill(if on {
            theme.accent.alpha(0.12)
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if on {
            theme.accent.alpha(0.18)
        } else {
            hover_fill(theme)
        })
        .focus_ring(2.0, 1.0, theme.selection)
}

/// The height of a scrolling picker list: its rows (30 pt + 2 pt gap), at most `max`, at least one
/// row (so the empty-state line still fits). A fixed height keeps the popover's own height exact.
fn list_height(rows: usize, max: f32) -> f32 {
    (rows as f32 * 32.0).clamp(36.0, max)
}

/// A fixed-height frame around a scrolling picker list.
fn list_box(list: El, rows: usize, max: f32) -> El {
    el().w_full().h(list_height(rows, max)).child(list)
}

fn check_slot(on: bool, theme: &PhoenixTheme) -> El {
    if on {
        icon(&assets::CHECK, 13.0).color(theme.accent)
    } else {
        el().size(13.0, 13.0)
    }
}

/// Keys of every text input the filter popovers draw with [`field`]. Window chords must not
/// fire while one has focus; `main::is_text_field_key` reads this list (a test keeps it complete).
pub(crate) const FIELD_KEYS: &[&str] = &[
    "filter-hex",
    "filter-tag-search",
    "filter-folder-search",
    "filter-ratio-min",
    "filter-ratio-max",
    "filter-date-from",
    "filter-date-to",
    "filter-size-min",
    "filter-size-max",
    "filter-w-min",
    "filter-w-max",
    "filter-h-min",
    "filter-h-max",
    "filter-dur-min",
    "filter-dur-max",
    "filter-kw-input",
    "filter-exif-camera",
    "filter-exif-lens",
    "filter-exif-iso-min",
    "filter-exif-iso-max",
    "filter-exif-aperture-min",
    "filter-exif-aperture-max",
    "filter-exif-focal-min",
    "filter-exif-focal-max",
    "filter-exif-shutter-min",
    "filter-exif-shutter-max",
];

/// A single-line input in a bordered well with an optional character limit.
#[allow(clippy::too_many_arguments)]
fn field_with_limit(
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    edit: &TextEdit,
    theme: &PhoenixTheme,
    mono: bool,
    max_len: Option<usize>,
    on_edit: fn(&mut DesktopState) -> &mut TextEdit,
    on_change: fn(&mut DesktopState),
) -> El {
    let style = if mono { TYPE_META.mono() } else { TYPE_META };
    let mut input = text_input(edit, style)
        .key(key)
        .label(label)
        .single_line()
        .align_y(Align::Center)
        .placeholder(placeholder, theme.text_tertiary)
        .color(theme.text_primary)
        .caret_color(theme.accent)
        .selection_color(theme.accent.alpha(0.25))
        .fill(Color::TRANSPARENT)
        .focusable(true)
        .grow(1.0)
        .min_w(0.0)
        .h(24.0)
        .on_edit(on_edit)
        .on_input_change(move |s: &mut DesktopState, _tx| on_change(s));
    if let Some(limit) = max_len {
        input = input.max_len(limit);
    }
    row()
        .key(format!("{key}-well"))
        .h(28.0)
        .px(8.0)
        .radius(ui::RADIUS_SMALL)
        .center_y()
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .min_w(0.0)
        .child(input)
}

/// A single-line input in a bordered well.
#[allow(clippy::too_many_arguments)]
fn field(
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    edit: &TextEdit,
    theme: &PhoenixTheme,
    mono: bool,
    on_edit: fn(&mut DesktopState) -> &mut TextEdit,
    on_change: fn(&mut DesktopState),
) -> El {
    field_with_limit(
        key,
        label,
        placeholder,
        edit,
        theme,
        mono,
        None,
        on_edit,
        on_change,
    )
}

fn labelled(label: &str, input: El, theme: &PhoenixTheme) -> El {
    row()
        .w_full()
        .gap(ui::GAP_ROW)
        .center_y()
        .child(
            text(label.to_string())
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w(52.0),
        )
        .child(input.grow(1.0))
}

fn clear_button(
    key: &'static str,
    label: &'static str,
    active: bool,
    theme: &PhoenixTheme,
    on: fn(&mut DesktopState),
) -> El {
    el().key(key)
        .h(28.0)
        .px(12.0)
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .radius(5.0)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .press_scale(0.97)
        .focus_ring(2.0, 1.0, theme.selection)
        .child(text(label).font(TYPE_CONTROL_MEDIUM).color(if active {
            theme.text_primary
        } else {
            theme.text_tertiary
        }))
        .on_press(on)
}

fn quick_row(items: Vec<El>) -> El {
    row()
        .w_full()
        .flex_wrap()
        .gap(ui::GAP_INLINE)
        .children(items)
}

// ── The dispatcher ──────────────────────────────────────────────────────────────────────

/// The filter popover for `state.filter_ui.kind`.
pub fn popover_view(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    let kind = state.filter_ui.kind;
    let base = panel(state, theme, cx).child(header(kind, theme));
    match kind {
        FilterKind::Add => add_menu(base, state, theme),
        FilterKind::Color => color_page(base, state, theme),
        FilterKind::Tags => tags_page(base, state, theme),
        FilterKind::Folder => folder_page(base, state, theme),
        FilterKind::Shape => shape_page(base, state, theme),
        FilterKind::Rating => rating_page(base, state, theme),
        FilterKind::Types => types_page(base, state, theme),
        FilterKind::Camera => camera_page(base, state, theme),
        FilterKind::DateAdded => date_page(base, state, theme, true),
        FilterKind::DateModified => date_page(base, state, theme, false),
        FilterKind::Size => size_page(base, state, theme),
        FilterKind::Dimensions => dimensions_page(base, state, theme),
        FilterKind::Duration => duration_page(base, state, theme),
        FilterKind::Note => keyword_page(base, state, theme, true),
        FilterKind::Url => keyword_page(base, state, theme, false),
    }
}

// ── `+` menu ────────────────────────────────────────────────────────────────────────────

fn add_menu(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    struct Entry {
        key: &'static str,
        label: &'static str,
        glyph: &'static rune::Icon,
        kind: FilterKind,
        active: bool,
    }
    let e = &state.extra;
    let entries = [
        Entry {
            key: "filter-add-date-added",
            label: "Date added",
            glyph: &CALENDAR,
            kind: FilterKind::DateAdded,
            active: e.added.is_some(),
        },
        Entry {
            key: "filter-add-date-modified",
            label: "Date modified",
            glyph: &CALENDAR,
            kind: FilterKind::DateModified,
            active: e.modified.is_some(),
        },
        Entry {
            key: "filter-add-size",
            label: "File size",
            glyph: &RULER,
            kind: FilterKind::Size,
            active: !e.size_bytes.is_unbounded(),
        },
        Entry {
            key: "filter-add-dimensions",
            label: "Dimensions",
            glyph: &DIMENSIONS,
            kind: FilterKind::Dimensions,
            active: !e.width.is_unbounded() || !e.height.is_unbounded(),
        },
        Entry {
            key: "filter-add-duration",
            label: "Duration (video)",
            glyph: &TIMER,
            kind: FilterKind::Duration,
            active: !e.duration_ms.is_unbounded(),
        },
        Entry {
            key: "filter-add-note",
            label: "Note",
            glyph: &NOTE,
            kind: FilterKind::Note,
            active: e.has_note.is_some() || !e.note_text.is_empty(),
        },
        Entry {
            key: "filter-add-url",
            label: "URL",
            glyph: &LINK,
            kind: FilterKind::Url,
            active: e.has_url.is_some() || !e.url_text.is_empty(),
        },
        Entry {
            key: "filter-add-camera",
            label: "Camera / EXIF",
            glyph: &CAMERA,
            kind: FilterKind::Camera,
            active: !e.exif.is_empty(),
        },
    ];
    let mut list = col().key("filter-add-list").w_full().gap(2.0);
    for entry in entries {
        let kind = entry.kind;
        list = list.child(
            list_row(entry.key.to_string(), entry.label, entry.active, theme)
                .child(icon(entry.glyph, 15.0).color(if entry.active {
                    theme.accent
                } else {
                    theme.text_secondary
                }))
                .child(
                    text(entry.label)
                        .font(TYPE_CONTROL)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(icon(&assets::CARET_RIGHT, 12.0).color(theme.text_tertiary))
                .on_press(move |s: &mut DesktopState| s.show_filter_page(kind)),
        );
    }
    let flags = quick_row(vec![
        pill(
            "filter-unseen".to_string(),
            "Unseen",
            state.filter.unseen_only,
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            s.filter.unseen_only = !s.filter.unseen_only;
            s.apply_filter_change();
        }),
        pill(
            "filter-favourite".to_string(),
            "Favorites",
            state.filter.favourite_only,
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            s.filter.favourite_only = !s.filter.favourite_only;
            s.apply_filter_change();
        }),
        pill(
            "filter-untagged".to_string(),
            "Untagged",
            state.untagged_only,
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            s.untagged_only = !s.untagged_only;
            s.apply_filter_change();
        }),
        pill(
            "filter-subfolders".to_string(),
            "Include Subfolders",
            state.include_subfolders,
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let next = !s.include_subfolders;
            s.set_include_subfolders(next);
        }),
    ]);
    base.child(list)
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(section("Quick filters", theme))
        .child(flags)
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(
            row()
                .key("filter-footer")
                .w_full()
                .gap(ui::GAP_ROW)
                .child(
                    el().key("filter-save-smart")
                        .grow(1.0)
                        .h(28.0)
                        .role("button")
                        .label("Save as Smart Folder")
                        .focusable(true)
                        .px(10.0)
                        .center()
                        .fill(theme.accent_fill)
                        .hover_brightness(0.92)
                        .radius(5.0)
                        .focus_ring(2.0, 1.0, theme.selection)
                        .child(
                            text("Save as Smart Folder")
                                .font(TYPE_CONTROL_MEDIUM)
                                .color(theme.on_accent),
                        )
                        .on_press(|s: &mut DesktopState| {
                            s.open_new_smart_folder_editor();
                        }),
                )
                .child(clear_button(
                    "filter-clear",
                    "Reset All",
                    true,
                    theme,
                    |s: &mut DesktopState| {
                        s.clear_filter_criteria();
                        s.apply_filter_change();
                    },
                )),
        )
}

// ── Color ───────────────────────────────────────────────────────────────────────────────

fn swatch(key: String, label: String, rgb: (u8, u8, u8), active: bool, theme: &PhoenixTheme) -> El {
    let dot_key = format!("{key}-dot");
    el().key(key)
        .size(24.0, 24.0)
        .radius(ui::RADIUS_PANEL)
        .center()
        .role("checkbox")
        .label(label)
        .focusable(true)
        .checked(active)
        .border(
            2.0,
            if active {
                theme.accent
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(hover_fill(theme))
        .focus_ring(2.0, 1.0, theme.selection)
        .child(
            el().key(dot_key)
                .size(16.0, 16.0)
                .radius(ui::RADIUS_CONTROL)
                .fill(rgba(rgb.0, rgb.1, rgb.2, 1.0))
                // A rim that reads on the panel for every swatch, the near-black one included
                // (the faint theme outline vanished around it on the dark panel).
                .border(1.0, swatch_rim(theme)),
        )
}

/// The rim of a colour swatch: light on the dark panel, dark on the light one.
fn swatch_rim(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(255, 255, 255, 0.34)
    } else {
        rgba(15, 23, 42, 0.30)
    }
}

fn color_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let named = ColorFilterBucket::ALL.iter().map(|bucket| {
        let bucket = *bucket;
        swatch(
            format!("filter-color-{}", bucket.key()),
            format!("{} color", bucket.label()),
            bucket.swatch_rgb(),
            state.active_color_filter == Some(bucket),
            theme,
        )
        .on_press(move |s: &mut DesktopState| {
            s.filter.oklab_bins.clear();
            s.extra.custom_color = None;
            s.active_color_filter = if s.active_color_filter == Some(bucket) {
                None
            } else {
                Some(bucket)
            };
            s.apply_filter_change();
        })
    });
    let current = state.extra.custom_color;
    let palette = PALETTE.iter().enumerate().map(|(i, rgb)| {
        let rgb = *rgb;
        let on = current.is_some_and(|c| (c.r, c.g, c.b) == rgb);
        swatch(
            format!("filter-palette-{i}"),
            format!("Color #{:02X}{:02X}{:02X}", rgb.0, rgb.1, rgb.2),
            rgb,
            on,
            theme,
        )
        .on_press(move |s: &mut DesktopState| {
            let tolerance = s.filter_ui.tolerance;
            s.set_custom_color(Some(CustomColor {
                r: rgb.0,
                g: rgb.1,
                b: rgb.2,
                tolerance,
            }));
        })
    });
    let preview = parse_hex_color(&state.filter_ui.hex_edit.text).unwrap_or((128, 128, 128));
    let tolerance = state.filter_ui.tolerance;
    let stepper =
        |key: &'static str, label: &'static str, glyph: &'static rune::Icon, delta: i32| {
            el().key(key)
                .size(24.0, 24.0)
                .radius(5.0)
                .center()
                .role("button")
                .label(label)
                .focusable(true)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .focus_ring(2.0, 1.0, theme.selection)
                .child(icon(glyph, 12.0).color(theme.text_secondary))
                .on_press(move |s: &mut DesktopState| s.step_color_tolerance(delta))
        };
    base.child(section("Hues", theme))
        .child(
            row()
                .key("filter-colors")
                .w_full()
                .flex_wrap()
                .gap(3.0)
                .children(named),
        )
        .child(section("Palette", theme))
        .child(
            row()
                .key("filter-palette")
                .w_full()
                .flex_wrap()
                .gap(3.0)
                .children(palette),
        )
        .child(section("Custom color", theme))
        .child(
            row()
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .child(
                    el().key("filter-hex-preview")
                        .size(22.0, 22.0)
                        .radius(ui::RADIUS_SMALL)
                        .fill(rgba(preview.0, preview.1, preview.2, 1.0))
                        .border(1.0, theme.img_outline),
                )
                .child(
                    field(
                        "filter-hex",
                        "Custom color hex",
                        "#RRGGBB",
                        &state.filter_ui.hex_edit,
                        theme,
                        true,
                        |s| &mut s.filter_ui.hex_edit,
                        DesktopState::apply_hex_edit,
                    )
                    .grow(1.0),
                ),
        )
        .child(
            row()
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .child(
                    text("Tolerance")
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .grow(1.0),
                )
                .child(stepper(
                    "filter-tolerance-down",
                    "Lower tolerance",
                    &assets::MINUS,
                    -10,
                ))
                .child(
                    text(format!("{tolerance}%"))
                        .key("filter-tolerance-value")
                        .font(TYPE_META_TABULAR)
                        .color(theme.text_primary)
                        .w(40.0)
                        .align(Align::Center),
                )
                .child(stepper(
                    "filter-tolerance-up",
                    "Raise tolerance",
                    &assets::PLUS,
                    10,
                )),
        )
        .child(clear_button(
            "filter-color-clear",
            "Clear color",
            state.active_color_filter.is_some()
                || state.extra.custom_color.is_some()
                || !state.filter.oklab_bins.is_empty(),
            theme,
            |s| {
                s.active_color_filter = None;
                s.filter.oklab_bins.clear();
                s.extra.custom_color = None;
                s.filter_ui.hex_edit = TextEdit::default();
                s.apply_filter_change();
            },
        ))
}

// ── Tags ────────────────────────────────────────────────────────────────────────────────

fn tags_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let (includes, excludes, any) = state.tag_filter_parts();
    let (exact_includes, exact_excludes) = state.tag_filter_exact_sets();
    let has_exact_includes = !exact_includes.is_empty();
    let mut any_pill = pill(
        "filter-tag-any".to_string(),
        "Any",
        any && !has_exact_includes,
        "radio",
        theme,
    );
    if has_exact_includes {
        any_pill = any_pill
            .opacity(0.45)
            .help("Exact-match tags only support All mode")
            .on_press(|s: &mut DesktopState| s.tag_filter_set_any(true));
    } else {
        any_pill = any_pill.on_press(|s: &mut DesktopState| s.tag_filter_set_any(true));
    }
    let mode = row().key("filter-tag-mode").gap(4.0).child(any_pill).child(
        pill(
            "filter-tag-all".to_string(),
            "All",
            !any || has_exact_includes,
            "radio",
            theme,
        )
        .on_press(|s: &mut DesktopState| s.tag_filter_set_any(false)),
    );
    let search = field(
        "filter-tag-search",
        "Search tags",
        "Search tags…",
        &state.filter_ui.tag_edit,
        theme,
        false,
        |s| &mut s.filter_ui.tag_edit,
        |s| s.refresh_filter_tag_rows(),
    );
    let mut list = col()
        .key("filter-tag-list")
        .w_full()
        .h_full()
        .gap(2.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0);
    if state.filter_ui.tag_rows.is_empty() {
        list = list.child(
            text("No tags match")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .px(8.0)
                .py(6.0),
        );
    }
    for row_data in &state.filter_ui.tag_rows {
        let id = row_data.id;
        let mark = if includes.contains(&id) {
            Some(TagMark::Include)
        } else if excludes.contains(&id) {
            Some(TagMark::Exclude)
        } else {
            None
        };
        let is_exact = match mark {
            Some(TagMark::Include) => exact_includes.contains(&id),
            Some(TagMark::Exclude) => exact_excludes.contains(&id),
            None => false,
        };
        let pal = tag_pill_palette(&row_data.name, &row_data.group, None, theme.dark);
        let a11y = match (mark, is_exact) {
            (Some(TagMark::Include), true) => format!("{} (included, exact only)", row_data.name),
            (Some(TagMark::Include), false) => format!("{} (included)", row_data.name),
            (Some(TagMark::Exclude), true) => format!("{} (excluded, exact only)", row_data.name),
            (Some(TagMark::Exclude), false) => format!("{} (excluded)", row_data.name),
            (None, _) => row_data.name.clone(),
        };
        let mut item = list_row(format!("filter-tag-{}", id.0), &a11y, mark.is_some(), theme)
            .child(el().size(8.0, 8.0).radius(4.0).fill(pal.dot))
            .child(
                text(row_data.name.clone())
                    .font(TYPE_CONTROL)
                    .color(if mark == Some(TagMark::Exclude) {
                        theme.destructive
                    } else {
                        pal.ink
                    })
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            );
        if row_data.count > 0 {
            item = item.child(
                text(format_count(row_data.count))
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_tertiary),
            );
        }
        if mark.is_some() {
            let exact_accent = if mark == Some(TagMark::Exclude) {
                theme.destructive
            } else {
                theme.accent
            };
            let exact_label = if is_exact {
                format!(
                    "Exact only for {} (click to include child tags)",
                    row_data.name
                )
            } else {
                format!(
                    "Include children for {} (click for exact match only)",
                    row_data.name
                )
            };
            let exact_help = if is_exact {
                "Exact only — child tags are not included (click to include children)"
            } else {
                "Include children — click to match this tag only"
            };
            item = item.child(
                el().key(format!("filter-tag-exact-{}", id.0))
                    .h(18.0)
                    .px(5.0)
                    .radius(4.0)
                    .center()
                    .role("switch")
                    .label(exact_label)
                    .help(exact_help)
                    .checked(is_exact)
                    .focusable(true)
                    .fill(if is_exact {
                        exact_accent.alpha(0.18)
                    } else {
                        theme.ctl
                    })
                    .hover_fill(if is_exact {
                        exact_accent.alpha(0.26)
                    } else {
                        theme.ctl_strong
                    })
                    .border(1.0, if is_exact { exact_accent } else { theme.border })
                    .focus_ring(2.0, 1.0, theme.selection)
                    .child(text("Exact").font(TYPE_MICRO).color(if is_exact {
                        exact_accent
                    } else {
                        theme.text_tertiary
                    }))
                    .on_press(move |s: &mut DesktopState| s.tag_filter_toggle_exact(id)),
            );
        }
        item = item
            .child(match mark {
                Some(TagMark::Include) => icon(&assets::CHECK, 13.0).color(theme.accent),
                Some(TagMark::Exclude) => icon(&assets::X_MARK, 13.0).color(theme.destructive),
                None => el().size(13.0, 13.0),
            })
            .child(
                el().key(format!("filter-tag-exclude-{}", id.0))
                    .size(20.0, 20.0)
                    .radius(4.0)
                    .center()
                    .role("button")
                    .label(format!("Exclude {}", row_data.name))
                    .help("Exclude this tag (or right-click the row)")
                    .focusable(true)
                    .hover_fill(theme.ctl_strong)
                    .focus_ring(2.0, 1.0, theme.selection)
                    .child(icon(&assets::MINUS, 12.0).color(theme.text_tertiary))
                    .on_press(move |s: &mut DesktopState| s.tag_filter_toggle_exclude(id)),
            )
            .on_press(move |s: &mut DesktopState| s.tag_filter_toggle_include(id))
            .on_secondary_press(
                move |s: &mut DesktopState, _p: PointerPress, _tx: &mut Tx| {
                    s.tag_filter_toggle_exclude(id)
                },
            );
        list = list.child(item);
    }
    base.child(
        row()
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(text("Match").font(TYPE_MICRO).color(theme.text_tertiary))
            .child(mode)
            .child(el().grow(1.0))
            .child(
                pill(
                    "filter-tag-untagged".to_string(),
                    "Untagged",
                    state.untagged_only,
                    "switch",
                    theme,
                )
                .on_press(|s: &mut DesktopState| {
                    s.untagged_only = !s.untagged_only;
                    s.apply_filter_change();
                }),
            ),
    )
    .child(search)
    .child(list_box(list, state.filter_ui.tag_rows.len(), 260.0))
    .child(
        text("Click to include · right-click or − to exclude · Exact matches this tag only")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary)
            .w_full()
            .wrap(),
    )
    .child(clear_button(
        "filter-tag-clear",
        "Clear tags",
        !state.filter.tags.is_empty(),
        theme,
        |s| s.tag_filter_clear(),
    ))
}

// ── Folder ──────────────────────────────────────────────────────────────────────────────

fn folder_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let search = field(
        "filter-folder-search",
        "Search folders",
        "Search folders…",
        &state.filter_ui.folder_edit,
        theme,
        false,
        |s| &mut s.filter_ui.folder_edit,
        |s| s.refresh_filter_folder_rows(),
    );
    let mut list = col()
        .key("filter-folder-list")
        .w_full()
        .h_full()
        .gap(2.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0);
    if state.filter_ui.folder_rows.is_empty() {
        list = list.child(
            text("No folders match")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .px(8.0)
                .py(6.0),
        );
    }
    for r in &state.filter_ui.folder_rows {
        let id = r.id;
        let on = state.extra.folders.contains(&id);
        let mut item = list_row(format!("filter-folder-{}", id.0), &r.name, on, theme)
            .child(icon(&assets::FOLDER_SIMPLE, 15.0).color(theme.chip_folder))
            .child(
                text(r.name.clone())
                    .font(TYPE_CONTROL)
                    .color(theme.text_primary)
                    .min_w(0.0)
                    .truncate(),
            );
        item = if r.path.is_empty() {
            item.child(el().grow(1.0))
        } else {
            item.child(
                text(format!("in {}", r.path))
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
        };
        item = item
            .child(
                text(format_count(r.count))
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_tertiary),
            )
            .child(check_slot(on, theme))
            .on_press(move |s: &mut DesktopState| s.toggle_filter_folder(id));
        list = list.child(item);
    }
    base.child(search)
        .child(list_box(list, state.filter_ui.folder_rows.len(), 260.0))
        .child(
            text(if state.filter_ui.folder_edit.text.trim().is_empty() {
                "Top-level folders · type to search every folder"
            } else {
                "Items in a picked folder or any of its subfolders"
            })
            .font(TYPE_MICRO)
            .color(theme.text_tertiary)
            .w_full()
            .wrap(),
        )
        .child(clear_button(
            "filter-folder-clear",
            "Clear folders",
            !state.extra.folders.is_empty(),
            theme,
            |s| s.set_extra(|e| e.folders.clear()),
        ))
}

// ── Shape ───────────────────────────────────────────────────────────────────────────────

fn shape_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let ratio = state.extra.ratio;
    let orient = state.orientation_filter;
    let any = orient.is_none() && ratio.is_none();
    let shape_glyph = |w: f32, h: f32, on: bool| {
        el().size(w, h)
            .radius(1.5)
            .border(
                1.5,
                if on {
                    theme.chip_shape
                } else {
                    theme.text_secondary
                },
            )
            .fill(if on {
                theme.chip_shape.alpha(0.35)
            } else {
                Color::TRANSPARENT
            })
    };
    let option = |key: &'static str, label: &'static str, on: bool, glyph: El| {
        list_row(key.to_string(), label, on, theme)
            .role("radio")
            .child(el().size(16.0, 16.0).center().child(glyph))
            .child(
                text(label)
                    .font(TYPE_CONTROL)
                    .color(theme.text_primary)
                    .grow(1.0),
            )
            .child(check_slot(on, theme))
    };
    let set = |o: Option<OrientationFilter>, r: Option<RatioFilter>| {
        move |s: &mut DesktopState| {
            s.orientation_filter = o;
            s.filter_ui.ratio_min_edit = TextEdit::default();
            s.filter_ui.ratio_max_edit = TextEdit::default();
            s.set_extra(|e| e.ratio = r);
        }
    };
    let presets = [
        ("filter-ratio-1-1", "1:1", 1.0f32),
        ("filter-ratio-4-3", "4:3", 4.0 / 3.0),
        ("filter-ratio-3-2", "3:2", 1.5),
        ("filter-ratio-16-9", "16:9", 16.0 / 9.0),
        ("filter-ratio-21-9", "21:9", 21.0 / 9.0),
        ("filter-ratio-9-16", "9:16", 9.0 / 16.0),
    ];
    let preset_pills = presets.iter().map(|(key, label, r)| {
        let r = *r;
        let on = ratio.is_some_and(|f| {
            f.min.is_some_and(|m| (m - r * 0.95).abs() < 0.01)
                && f.max.is_some_and(|m| (m - r * 1.05).abs() < 0.01)
        });
        pill(key.to_string(), label, on, "radio", theme).on_press(move |s: &mut DesktopState| {
            s.orientation_filter = None;
            s.filter_ui.ratio_min_edit = TextEdit::new(format!("{:.2}", r * 0.95));
            s.filter_ui.ratio_max_edit = TextEdit::new(format!("{:.2}", r * 1.05));
            s.set_extra(|e| {
                e.ratio = Some(RatioFilter {
                    min: Some(r * 0.95),
                    max: Some(r * 1.05),
                });
            });
        })
    });
    base.child(
        col()
            .key("filter-shapes")
            .w_full()
            .gap(2.0)
            .child(
                option(
                    "filter-shape-any",
                    "Any shape",
                    any,
                    el().size(8.0, 8.0)
                        .radius(4.0)
                        .border(1.5, theme.text_secondary),
                )
                .on_press(set(None, None)),
            )
            .child(
                option(
                    "filter-orientation-portrait",
                    "Portrait",
                    orient == Some(OrientationFilter::Portrait),
                    shape_glyph(7.0, 11.0, orient == Some(OrientationFilter::Portrait)),
                )
                .on_press(set(Some(OrientationFilter::Portrait), None)),
            )
            .child(
                option(
                    "filter-orientation-landscape",
                    "Landscape",
                    orient == Some(OrientationFilter::Landscape),
                    shape_glyph(12.0, 8.0, orient == Some(OrientationFilter::Landscape)),
                )
                .on_press(set(Some(OrientationFilter::Landscape), None)),
            )
            .child(
                option(
                    "filter-orientation-square",
                    "Square",
                    orient == Some(OrientationFilter::Square),
                    shape_glyph(10.0, 10.0, orient == Some(OrientationFilter::Square)),
                )
                .on_press(set(Some(OrientationFilter::Square), None)),
            )
            .child(
                option(
                    "filter-shape-panorama",
                    "Panorama (2:1 and wider)",
                    ratio.is_some_and(|r| r.is_panorama()),
                    shape_glyph(14.0, 6.0, ratio.is_some_and(|r| r.is_panorama())),
                )
                .on_press(set(None, Some(RatioFilter::panorama()))),
            ),
    )
    .child(section("Ratio presets", theme))
    .child(quick_row(preset_pills.collect()))
    .child(section("Custom ratio (width ÷ height)", theme))
    .child(
        row()
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(
                field(
                    "filter-ratio-min",
                    "Minimum ratio",
                    "min · 1.5 or 3:2",
                    &state.filter_ui.ratio_min_edit,
                    theme,
                    false,
                    |s| &mut s.filter_ui.ratio_min_edit,
                    DesktopState::apply_ratio_edits,
                )
                .grow(1.0),
            )
            .child(text("to").font(TYPE_MICRO).color(theme.text_tertiary))
            .child(
                field(
                    "filter-ratio-max",
                    "Maximum ratio",
                    "max",
                    &state.filter_ui.ratio_max_edit,
                    theme,
                    false,
                    |s| &mut s.filter_ui.ratio_max_edit,
                    DesktopState::apply_ratio_edits,
                )
                .grow(1.0),
            ),
    )
}

// ── Rating ──────────────────────────────────────────────────────────────────────────────

fn rating_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    const MIN: [(&str, &str, Option<u8>); 6] = [
        ("filter-rating-any", "Any", None),
        ("filter-rating-1", "1★+", Some(1)),
        ("filter-rating-2", "2★+", Some(2)),
        ("filter-rating-3", "3★+", Some(3)),
        ("filter-rating-4", "4★+", Some(4)),
        ("filter-rating-5", "5★", Some(5)),
    ];
    let min = MIN.iter().map(|(key, label, level)| {
        let level = *level;
        pill(
            key.to_string(),
            label,
            state.filter.min_rating == level,
            "radio",
            theme,
        )
        .on_press(move |s: &mut DesktopState| {
            s.filter.min_rating = level;
            s.apply_filter_change();
        })
    });
    let exact = [
        ("filter-star-0", "Unrated", 0u8),
        ("filter-star-1", "1★", 1),
        ("filter-star-2", "2★", 2),
        ("filter-star-3", "3★", 3),
        ("filter-star-4", "4★", 4),
        ("filter-star-5", "5★", 5),
    ]
    .into_iter()
    .map(|(key, label, stars)| {
        pill(
            key.to_string(),
            label,
            state.extra.rating_set & (1 << stars) != 0,
            "checkbox",
            theme,
        )
        .on_press(move |s: &mut DesktopState| s.toggle_filter_rating(stars))
    });
    base.child(section("At least", theme))
        .child(
            row()
                .key("filter-ratings")
                .w_full()
                .flex_wrap()
                .gap(4.0)
                .children(min),
        )
        .child(section("Exactly (pick several)", theme))
        .child(
            row()
                .key("filter-exact-ratings")
                .w_full()
                .flex_wrap()
                .gap(4.0)
                .children(exact),
        )
}

// ── Types ───────────────────────────────────────────────────────────────────────────────

fn types_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let label_of = |k: MediaKind| match k {
        MediaKind::Image => ("filter-kind-image", "Image"),
        MediaKind::Video => ("filter-kind-video", "Video"),
        MediaKind::AnimatedImage => ("filter-kind-animated", "Animated / GIF"),
        MediaKind::Other => ("filter-kind-other", "Other"),
    };
    let fallback = [
        MediaKind::Image,
        MediaKind::Video,
        MediaKind::AnimatedImage,
        MediaKind::Other,
    ]
    .map(|k| (k, 0u32));
    let counted: &[(MediaKind, u32)] = if state.filter_ui.kinds.is_empty() {
        &fallback
    } else {
        &state.filter_ui.kinds
    };
    let kinds = counted.iter().map(|(k, n)| {
        let kind = *k;
        let (key, label) = label_of(kind);
        let on = state.filter.kinds.contains(&kind);
        let caption = if *n > 0 {
            format!("{label} {}", format_count(*n))
        } else {
            label.to_string()
        };
        pill(key.to_string(), &caption, on, "checkbox", theme)
            .on_press(move |s: &mut DesktopState| s.toggle_filter_kind(kind))
    });
    let mut list = col()
        .key("filter-ext-list")
        .w_full()
        .h_full()
        .gap(2.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0);
    for (ext, count) in &state.filter_ui.types {
        let on = state
            .filter
            .extensions
            .iter()
            .any(|e| e.eq_ignore_ascii_case(ext));
        let name = ext.clone();
        let mut item = list_row(format!("filter-ext-{ext}"), &ext.to_uppercase(), on, theme).child(
            text(ext.to_uppercase())
                .font(TYPE_CONTROL)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0),
        );
        if *count > 0 {
            item = item.child(
                text(format_count(*count))
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_tertiary),
            );
        }
        list = list.child(
            item.child(check_slot(on, theme))
                .on_press(move |s: &mut DesktopState| s.toggle_filter_extension(&name)),
        );
    }
    base.child(section("Kind", theme))
        .child(
            row()
                .key("filter-kinds")
                .w_full()
                .flex_wrap()
                .gap(ui::GAP_INLINE)
                .children(kinds),
        )
        .child(section("File formats", theme))
        .child(list_box(list, state.filter_ui.types.len(), 220.0))
        .child(clear_button(
            "filter-types-clear",
            "Clear types",
            !state.filter.kinds.is_empty() || !state.filter.extensions.is_empty(),
            theme,
            |s| {
                s.filter.kinds.clear();
                s.filter.extensions.clear();
                s.apply_filter_change();
            },
        ))
}

// ── Date ────────────────────────────────────────────────────────────────────────────────

fn date_page(base: El, state: &DesktopState, theme: &PhoenixTheme, added: bool) -> El {
    let which = if added {
        FilterKind::DateAdded
    } else {
        FilterKind::DateModified
    };
    let current = if added {
        state.extra.added
    } else {
        state.extra.modified
    };
    let presets = TimePreset::LISTED.iter().map(|preset| {
        let preset = *preset;
        let on = current.is_some_and(|t| t.preset == preset);
        list_row(
            format!("filter-date-{}", preset.key()),
            preset.label(),
            on,
            theme,
        )
        .role("radio")
        .child(
            text(preset.label())
                .font(TYPE_CONTROL)
                .color(theme.text_primary)
                .grow(1.0),
        )
        .child(check_slot(on, theme))
        .on_press(move |s: &mut DesktopState| {
            s.filter_ui.from_edit = TextEdit::default();
            s.filter_ui.to_edit = TextEdit::default();
            let value = TimeFilter::preset(preset, now_ms());
            s.set_date_filter(which, value);
        })
    });
    let apply: fn(&mut DesktopState) = if added {
        |s| s.apply_date_edits(FilterKind::DateAdded)
    } else {
        |s| s.apply_date_edits(FilterKind::DateModified)
    };
    base.child(
        col()
            .key("filter-date-presets")
            .w_full()
            .gap(2.0)
            .children(presets),
    )
    .child(section("Custom range (YYYY-MM-DD)", theme))
    .child(labelled(
        "From",
        field(
            "filter-date-from",
            "From date",
            "2026-01-01",
            &state.filter_ui.from_edit,
            theme,
            true,
            |s| &mut s.filter_ui.from_edit,
            apply,
        ),
        theme,
    ))
    .child(labelled(
        "To",
        field(
            "filter-date-to",
            "To date",
            "2026-12-31",
            &state.filter_ui.to_edit,
            theme,
            true,
            |s| &mut s.filter_ui.to_edit,
            apply,
        ),
        theme,
    ))
    .child(
        text(current.map_or_else(|| "Any time".to_string(), |t| t.label()))
            .key("filter-date-readout")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary),
    )
    .child(if added {
        clear_button(
            "filter-date-clear",
            "Clear date",
            current.is_some(),
            theme,
            |s| {
                s.filter_ui.from_edit = TextEdit::default();
                s.filter_ui.to_edit = TextEdit::default();
                s.set_date_filter(FilterKind::DateAdded, None);
            },
        )
    } else {
        clear_button(
            "filter-date-clear",
            "Clear date",
            current.is_some(),
            theme,
            |s| {
                s.filter_ui.from_edit = TextEdit::default();
                s.filter_ui.to_edit = TextEdit::default();
                s.set_date_filter(FilterKind::DateModified, None);
            },
        )
    })
}

// ── Size, dimensions, duration ──────────────────────────────────────────────────────────

fn size_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let presets: [(&str, &str, Option<u64>, Option<u64>); 4] = [
        ("filter-size-small", "Under 1 MB", None, Some(1_000_000)),
        (
            "filter-size-medium",
            "1–10 MB",
            Some(1_000_000),
            Some(10_000_000),
        ),
        ("filter-size-large", "Over 10 MB", Some(10_000_000), None),
        ("filter-size-huge", "Over 100 MB", Some(100_000_000), None),
    ];
    let cur = state.extra.size_bytes;
    let pills = presets.iter().map(|(key, label, min, max)| {
        let (min, max) = (*min, *max);
        pill(
            key.to_string(),
            label,
            cur.min == min && cur.max == max,
            "radio",
            theme,
        )
        .on_press(move |s: &mut DesktopState| {
            s.filter_ui.min_edit = min
                .map(|v| TextEdit::new(format_size_short(v)))
                .unwrap_or_default();
            s.filter_ui.max_edit = max
                .map(|v| TextEdit::new(format_size_short(v)))
                .unwrap_or_default();
            s.set_extra(|e| e.size_bytes = Span { min, max });
        })
    });
    base.child(quick_row(pills.collect()))
        .child(section("Custom range (e.g. 500 KB, 2 MB)", theme))
        .child(labelled(
            "Min",
            field(
                "filter-size-min",
                "Minimum file size",
                "no minimum",
                &state.filter_ui.min_edit,
                theme,
                false,
                |s| &mut s.filter_ui.min_edit,
                DesktopState::apply_size_edits,
            ),
            theme,
        ))
        .child(labelled(
            "Max",
            field(
                "filter-size-max",
                "Maximum file size",
                "no maximum",
                &state.filter_ui.max_edit,
                theme,
                false,
                |s| &mut s.filter_ui.max_edit,
                DesktopState::apply_size_edits,
            ),
            theme,
        ))
        .child(clear_button(
            "filter-size-clear",
            "Clear size",
            !cur.is_unbounded(),
            theme,
            |s| {
                s.filter_ui.min_edit = TextEdit::default();
                s.filter_ui.max_edit = TextEdit::default();
                s.set_extra(|e| e.size_bytes = Span::default());
            },
        ))
}

fn dimensions_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let presets: [(&str, &str, Option<u32>, Option<u32>); 4] = [
        ("filter-dim-small", "Under 800 px", None, Some(799)),
        ("filter-dim-hd", "HD+ (1280 px)", Some(1280), None),
        ("filter-dim-fhd", "Full HD+ (1920 px)", Some(1920), None),
        ("filter-dim-4k", "4K+ (3840 px)", Some(3840), None),
    ];
    let cur = state.extra.width;
    let pills = presets.iter().map(|(key, label, min, max)| {
        let (min, max) = (*min, *max);
        pill(
            key.to_string(),
            label,
            cur.min == min && cur.max == max && state.extra.height.is_unbounded(),
            "radio",
            theme,
        )
        .on_press(move |s: &mut DesktopState| {
            s.filter_ui.w_min_edit = min
                .map(|v| TextEdit::new(v.to_string()))
                .unwrap_or_default();
            s.filter_ui.w_max_edit = max
                .map(|v| TextEdit::new(v.to_string()))
                .unwrap_or_default();
            s.filter_ui.h_min_edit = TextEdit::default();
            s.filter_ui.h_max_edit = TextEdit::default();
            s.set_extra(|e| {
                e.width = Span { min, max };
                e.height = Span::default();
            });
        })
    });
    let pair = |label: &'static str,
                kmin: &'static str,
                kmax: &'static str,
                a: &TextEdit,
                b: &TextEdit,
                ea: fn(&mut DesktopState) -> &mut TextEdit,
                eb: fn(&mut DesktopState) -> &mut TextEdit| {
        labelled(
            label,
            row()
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .child(
                    field(
                        kmin,
                        "Minimum pixels",
                        "min",
                        a,
                        theme,
                        false,
                        ea,
                        DesktopState::apply_dimension_edits,
                    )
                    .grow(1.0),
                )
                .child(text("to").font(TYPE_MICRO).color(theme.text_tertiary))
                .child(
                    field(
                        kmax,
                        "Maximum pixels",
                        "max",
                        b,
                        theme,
                        false,
                        eb,
                        DesktopState::apply_dimension_edits,
                    )
                    .grow(1.0),
                ),
            theme,
        )
    };
    let ui = &state.filter_ui;
    base.child(quick_row(pills.collect()))
        .child(section("Pixels", theme))
        .child(pair(
            "Width",
            "filter-w-min",
            "filter-w-max",
            &ui.w_min_edit,
            &ui.w_max_edit,
            |s| &mut s.filter_ui.w_min_edit,
            |s| &mut s.filter_ui.w_max_edit,
        ))
        .child(pair(
            "Height",
            "filter-h-min",
            "filter-h-max",
            &ui.h_min_edit,
            &ui.h_max_edit,
            |s| &mut s.filter_ui.h_min_edit,
            |s| &mut s.filter_ui.h_max_edit,
        ))
        .child(clear_button(
            "filter-dim-clear",
            "Clear dimensions",
            !state.extra.width.is_unbounded() || !state.extra.height.is_unbounded(),
            theme,
            |s| {
                for e in [
                    &mut s.filter_ui.w_min_edit,
                    &mut s.filter_ui.w_max_edit,
                    &mut s.filter_ui.h_min_edit,
                    &mut s.filter_ui.h_max_edit,
                ] {
                    *e = TextEdit::default();
                }
                s.set_extra(|e| {
                    e.width = Span::default();
                    e.height = Span::default();
                });
            },
        ))
}

fn duration_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let presets: [(&str, &str, Option<u64>, Option<u64>); 4] = [
        ("filter-dur-short", "Under 10 s", None, Some(10_000)),
        (
            "filter-dur-medium",
            "10 s – 1 min",
            Some(10_000),
            Some(60_000),
        ),
        ("filter-dur-long", "1 – 5 min", Some(60_000), Some(300_000)),
        ("filter-dur-longer", "Over 5 min", Some(300_000), None),
    ];
    let cur = state.extra.duration_ms;
    let pills = presets.iter().map(|(key, label, min, max)| {
        let (min, max) = (*min, *max);
        pill(
            key.to_string(),
            label,
            cur.min == min && cur.max == max,
            "radio",
            theme,
        )
        .on_press(move |s: &mut DesktopState| {
            s.filter_ui.min_edit = min
                .map(|v| TextEdit::new(format_duration_short(v)))
                .unwrap_or_default();
            s.filter_ui.max_edit = max
                .map(|v| TextEdit::new(format_duration_short(v)))
                .unwrap_or_default();
            s.set_extra(|e| e.duration_ms = Span { min, max });
        })
    });
    base.child(quick_row(pills.collect()))
        .child(section("Custom range (seconds or m:ss)", theme))
        .child(labelled(
            "Min",
            field(
                "filter-dur-min",
                "Minimum duration",
                "no minimum",
                &state.filter_ui.min_edit,
                theme,
                false,
                |s| &mut s.filter_ui.min_edit,
                DesktopState::apply_duration_edits,
            ),
            theme,
        ))
        .child(labelled(
            "Max",
            field(
                "filter-dur-max",
                "Maximum duration",
                "no maximum",
                &state.filter_ui.max_edit,
                theme,
                false,
                |s| &mut s.filter_ui.max_edit,
                DesktopState::apply_duration_edits,
            ),
            theme,
        ))
        .child(clear_button(
            "filter-dur-clear",
            "Clear duration",
            !cur.is_unbounded(),
            theme,
            |s| {
                s.filter_ui.min_edit = TextEdit::default();
                s.filter_ui.max_edit = TextEdit::default();
                s.set_extra(|e| e.duration_ms = Span::default());
            },
        ))
}

// ── Note / URL ──────────────────────────────────────────────────────────────────────────

fn keyword_page(base: El, state: &DesktopState, theme: &PhoenixTheme, note: bool) -> El {
    let (has, text_now) = if note {
        (state.extra.has_note, state.extra.note_text.clone())
    } else {
        (state.extra.has_url, state.extra.url_text.clone())
    };
    let noun = if note { "note" } else { "URL" };
    let mk = |key: &'static str, label: String, value: Option<bool>| {
        pill(key.to_string(), &label, has == value, "radio", theme).on_press(
            move |s: &mut DesktopState| {
                s.filter_ui.keyword_edit = TextEdit::default();
                s.set_extra(|e| {
                    if note {
                        e.has_note = value;
                        e.note_text.clear();
                    } else {
                        e.has_url = value;
                        e.url_text.clear();
                    }
                });
            },
        )
    };
    let apply: fn(&mut DesktopState) = if note {
        |s| {
            let t = s.filter_ui.keyword_edit.text.trim().to_string();
            s.set_extra(|e| {
                e.has_note = None;
                e.note_text = t;
            });
        }
    } else {
        |s| {
            let t = s.filter_ui.keyword_edit.text.trim().to_string();
            s.set_extra(|e| {
                e.has_url = None;
                e.url_text = t;
            });
        }
    };
    base.child(quick_row(vec![
        mk("filter-kw-any", "Any".to_string(), None),
        mk("filter-kw-has", format!("Has a {noun}"), Some(true)),
        mk("filter-kw-none", format!("No {noun}"), Some(false)),
    ]))
    .child(section(
        if note {
            "Note contains"
        } else {
            "URL contains"
        },
        theme,
    ))
    .child(field(
        "filter-kw-input",
        if note { "Note keyword" } else { "URL keyword" },
        if note {
            "keyword in the note…"
        } else {
            "e.g. pixiv.net"
        },
        &state.filter_ui.keyword_edit,
        theme,
        false,
        |s| &mut s.filter_ui.keyword_edit,
        apply,
    ))
    .child(
        text("Three or more characters use the fast text index")
            .font(TYPE_MICRO)
            .color(theme.text_tertiary)
            .w_full()
            .wrap(),
    )
    .child(clear_button(
        "filter-kw-clear",
        if note {
            "Clear note filter"
        } else {
            "Clear URL filter"
        },
        has.is_some() || !text_now.is_empty(),
        theme,
        if note {
            |s| {
                s.filter_ui.keyword_edit = TextEdit::default();
                s.set_extra(|e| {
                    e.has_note = None;
                    e.note_text.clear();
                });
            }
        } else {
            |s| {
                s.filter_ui.keyword_edit = TextEdit::default();
                s.set_extra(|e| {
                    e.has_url = None;
                    e.url_text.clear();
                });
            }
        },
    ))
}

fn camera_page(base: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let exif = &state.extra.exif;
    let ui = &state.filter_ui.exif_edits;

    let presets = quick_row(vec![
        pill(
            "filter-exif-preset-low-iso".into(),
            "ISO ≤ 400",
            exif.iso.min.is_none() && exif.iso.max == Some(400),
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let clear = s.extra.exif.iso.min.is_none() && s.extra.exif.iso.max == Some(400);
            let next = if clear {
                Span::default()
            } else {
                Span {
                    min: None,
                    max: Some(400),
                }
            };
            s.filter_ui.exif_edits.iso_min = TextEdit::default();
            s.filter_ui.exif_edits.iso_max = next
                .max
                .map(|v| TextEdit::new(v.to_string()))
                .unwrap_or_default();
            s.set_extra(|e| e.exif.iso = next);
        }),
        pill(
            "filter-exif-preset-high-iso".into(),
            "ISO ≥ 1600",
            exif.iso.min == Some(1600) && exif.iso.max.is_none(),
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let clear = s.extra.exif.iso.min == Some(1600) && s.extra.exif.iso.max.is_none();
            let next = if clear {
                Span::default()
            } else {
                Span {
                    min: Some(1600),
                    max: None,
                }
            };
            s.filter_ui.exif_edits.iso_min = next
                .min
                .map(|v| TextEdit::new(v.to_string()))
                .unwrap_or_default();
            s.filter_ui.exif_edits.iso_max = TextEdit::default();
            s.set_extra(|e| e.exif.iso = next);
        }),
        pill(
            "filter-exif-preset-fast-lens".into(),
            "≤ f/2.8",
            exif.aperture.min.is_none()
                && exif.aperture.max.is_some_and(|v| (v - 2.8).abs() < 0.01),
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let clear = s.extra.exif.aperture.min.is_none()
                && s.extra
                    .exif
                    .aperture
                    .max
                    .is_some_and(|v| (v - 2.8).abs() < 0.01);
            let next = if clear {
                Span::default()
            } else {
                Span {
                    min: None,
                    max: Some(2.8),
                }
            };
            s.filter_ui.exif_edits.aperture_min = TextEdit::default();
            s.filter_ui.exif_edits.aperture_max = if clear {
                TextEdit::default()
            } else {
                TextEdit::new("2.8")
            };
            s.set_extra(|e| e.exif.aperture = next);
        }),
        pill(
            "filter-exif-preset-50mm".into(),
            "50 mm",
            exif.focal_length_mm
                .min
                .is_some_and(|v| (v - 50.0).abs() < 0.1)
                && exif
                    .focal_length_mm
                    .max
                    .is_some_and(|v| (v - 50.0).abs() < 0.1),
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let clear = s
                .extra
                .exif
                .focal_length_mm
                .min
                .is_some_and(|v| (v - 50.0).abs() < 0.1)
                && s.extra
                    .exif
                    .focal_length_mm
                    .max
                    .is_some_and(|v| (v - 50.0).abs() < 0.1);
            let next = if clear {
                Span::default()
            } else {
                Span {
                    min: Some(50.0),
                    max: Some(50.0),
                }
            };
            s.filter_ui.exif_edits.focal_min = if clear {
                TextEdit::default()
            } else {
                TextEdit::new("50")
            };
            s.filter_ui.exif_edits.focal_max = if clear {
                TextEdit::default()
            } else {
                TextEdit::new("50")
            };
            s.set_extra(|e| e.exif.focal_length_mm = next);
        }),
        pill(
            "filter-exif-preset-has-gps".into(),
            "Has GPS",
            exif.has_gps == Some(true),
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let next = if s.extra.exif.has_gps == Some(true) {
                None
            } else {
                Some(true)
            };
            s.filter_ui.exif_edits.has_gps = next;
            s.set_extra(|e| e.exif.has_gps = next);
        }),
        pill(
            "filter-exif-preset-no-gps".into(),
            "No GPS",
            exif.has_gps == Some(false),
            "switch",
            theme,
        )
        .on_press(|s: &mut DesktopState| {
            let next = if s.extra.exif.has_gps == Some(false) {
                None
            } else {
                Some(false)
            };
            s.filter_ui.exif_edits.has_gps = next;
            s.set_extra(|e| e.exif.has_gps = next);
        }),
    ]);

    let range_pair = |label: &'static str,
                      kmin: &'static str,
                      kmax: &'static str,
                      pmin: &'static str,
                      pmax: &'static str,
                      max_len: usize,
                      a: &TextEdit,
                      b: &TextEdit,
                      ea: fn(&mut DesktopState) -> &mut TextEdit,
                      eb: fn(&mut DesktopState) -> &mut TextEdit| {
        labelled(
            label,
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .center_y()
                .child(
                    field_with_limit(
                        kmin,
                        label,
                        pmin,
                        a,
                        theme,
                        false,
                        Some(max_len),
                        ea,
                        DesktopState::apply_exif_edits,
                    )
                    .grow(1.0),
                )
                .child(text("–").font(TYPE_MICRO).color(theme.text_tertiary))
                .child(
                    field_with_limit(
                        kmax,
                        label,
                        pmax,
                        b,
                        theme,
                        false,
                        Some(max_len),
                        eb,
                        DesktopState::apply_exif_edits,
                    )
                    .grow(1.0),
                ),
            theme,
        )
    };

    let body = col()
        .key("filter-exif-body")
        .w_full()
        .gap(8.0)
        .child(presets)
        .child(labelled(
            "Camera",
            field_with_limit(
                "filter-exif-camera",
                "Camera make or model",
                "Sony, Canon…",
                &ui.camera,
                theme,
                true,
                Some(120),
                |s| &mut s.filter_ui.exif_edits.camera,
                DesktopState::apply_exif_edits,
            )
            .grow(1.0),
            theme,
        ))
        .child(labelled(
            "Lens",
            field_with_limit(
                "filter-exif-lens",
                "Lens model",
                "50mm, 24-70…",
                &ui.lens,
                theme,
                false,
                Some(120),
                |s| &mut s.filter_ui.exif_edits.lens,
                DesktopState::apply_exif_edits,
            )
            .grow(1.0),
            theme,
        ))
        .child(range_pair(
            "ISO",
            "filter-exif-iso-min",
            "filter-exif-iso-max",
            "min",
            "max",
            12,
            &ui.iso_min,
            &ui.iso_max,
            |s| &mut s.filter_ui.exif_edits.iso_min,
            |s| &mut s.filter_ui.exif_edits.iso_max,
        ))
        .child(range_pair(
            "Aperture",
            "filter-exif-aperture-min",
            "filter-exif-aperture-max",
            "f/1.4",
            "f/16",
            12,
            &ui.aperture_min,
            &ui.aperture_max,
            |s| &mut s.filter_ui.exif_edits.aperture_min,
            |s| &mut s.filter_ui.exif_edits.aperture_max,
        ))
        .child(range_pair(
            "Focal",
            "filter-exif-focal-min",
            "filter-exif-focal-max",
            "24 mm",
            "200 mm",
            12,
            &ui.focal_min,
            &ui.focal_max,
            |s| &mut s.filter_ui.exif_edits.focal_min,
            |s| &mut s.filter_ui.exif_edits.focal_max,
        ))
        .child(range_pair(
            "Shutter",
            "filter-exif-shutter-min",
            "filter-exif-shutter-max",
            "1/1000",
            "2 s",
            16,
            &ui.shutter_min,
            &ui.shutter_max,
            |s| &mut s.filter_ui.exif_edits.shutter_min,
            |s| &mut s.filter_ui.exif_edits.shutter_max,
        ));

    base.child(body).child(clear_button(
        "filter-exif-clear",
        "Clear camera filter",
        !exif.is_empty(),
        theme,
        |s| {
            s.filter_ui.exif_edits = crate::filters::ExifFilterEdits::default();
            s.set_extra(|e| e.exif = crate::filters::ExifFilter::default());
        },
    ))
}

// ── Active chips ────────────────────────────────────────────────────────────────────────

/// One removable chip of an active extra filter.
fn extra_chip(
    key: String,
    label: String,
    tint: Color,
    glyph: Option<&'static rune::Icon>,
    theme: &PhoenixTheme,
    on_remove: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let a11y = format!("Remove filter {label}");
    let mut chip = el()
        .key(key.clone())
        .h(24.0)
        .pl(8.0)
        .pr(6.0)
        .gap(5.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .center()
        .role("button")
        .label(a11y.clone())
        .help(format!("{a11y} (click to remove)"))
        .focusable(true)
        .checked(true)
        .press_scale(0.96)
        .fill(tint.alpha(if theme.dark { 0.16 } else { 0.12 }))
        .border(1.0, tint.alpha(0.50))
        .hover_fill(tint.alpha(0.26))
        .focus_ring(2.0, 1.0, theme.selection)
        .on_press(on_remove);
    if let Some(g) = glyph {
        chip = chip.child(icon(g, 12.0).color(tint));
    }
    chip.child(
        text(label)
            .key(format!("{key}-label"))
            .font(crate::theme::TYPE_META_MEDIUM)
            .color(theme.text_primary),
    )
    .child(icon(&assets::X_MARK, 9.0).color(theme.text_secondary))
}

/// The removable chips of every active filter that lives in `state.extra` (plus the rating
/// minimum): the strip pins them in front of the filter buttons.
pub fn extra_active_chips(state: &DesktopState, theme: &PhoenixTheme) -> Vec<El> {
    let e = &state.extra;
    let mut out: Vec<El> = Vec::new();
    if let Some(t) = e.added {
        out.push(extra_chip(
            "fa-added".into(),
            format!("Added: {}", t.label()),
            theme.chip_type,
            Some(&CALENDAR),
            theme,
            |s| s.set_date_filter(FilterKind::DateAdded, None),
        ));
    }
    if let Some(t) = e.modified {
        out.push(extra_chip(
            "fa-modified".into(),
            format!("Modified: {}", t.label()),
            theme.chip_type,
            Some(&CALENDAR),
            theme,
            |s| s.set_date_filter(FilterKind::DateModified, None),
        ));
    }
    if !e.size_bytes.is_unbounded() {
        let label = match (e.size_bytes.min, e.size_bytes.max) {
            (Some(a), Some(b)) => format!("{} – {}", format_size_short(a), format_size_short(b)),
            (Some(a), None) => format!("≥ {}", format_size_short(a)),
            (None, Some(b)) => format!("≤ {}", format_size_short(b)),
            (None, None) => String::new(),
        };
        out.push(extra_chip(
            "fa-size".into(),
            format!("Size {label}"),
            theme.chip_type,
            Some(&RULER),
            theme,
            |s| s.set_extra(|e| e.size_bytes = Span::default()),
        ));
    }
    if !e.width.is_unbounded() || !e.height.is_unbounded() {
        let span = |label: &str, s: Span<u32>| match (s.min, s.max) {
            (Some(a), Some(b)) => format!("{label} {a}–{b}"),
            (Some(a), None) => format!("{label} ≥ {a}"),
            (None, Some(b)) => format!("{label} ≤ {b}"),
            (None, None) => String::new(),
        };
        let label = [span("W", e.width), span("H", e.height)]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        out.push(extra_chip(
            "fa-dims".into(),
            label,
            theme.chip_shape,
            Some(&DIMENSIONS),
            theme,
            |s| {
                s.set_extra(|e| {
                    e.width = Span::default();
                    e.height = Span::default();
                })
            },
        ));
    }
    if !e.duration_ms.is_unbounded() {
        let label = match (e.duration_ms.min, e.duration_ms.max) {
            (Some(a), Some(b)) => format!(
                "{} – {}",
                format_duration_short(a),
                format_duration_short(b)
            ),
            (Some(a), None) => format!("≥ {}", format_duration_short(a)),
            (None, Some(b)) => format!("≤ {}", format_duration_short(b)),
            (None, None) => String::new(),
        };
        out.push(extra_chip(
            "fa-duration".into(),
            format!("Duration {label}"),
            theme.chip_type,
            Some(&TIMER),
            theme,
            |s| s.set_extra(|e| e.duration_ms = Span::default()),
        ));
    }
    if let Some(r) = e.ratio {
        out.push(extra_chip(
            "fa-ratio".into(),
            r.label(),
            theme.chip_shape,
            Some(&SHAPES),
            theme,
            |s| {
                s.filter_ui.ratio_min_edit = TextEdit::default();
                s.filter_ui.ratio_max_edit = TextEdit::default();
                s.set_extra(|e| e.ratio = None)
            },
        ));
    }
    if e.rating_set != 0 {
        let label = (0..=5u8)
            .filter(|n| e.rating_set & (1 << n) != 0)
            .map(|n| {
                if n == 0 {
                    "Unrated".to_string()
                } else {
                    format!("{n}★")
                }
            })
            .collect::<Vec<_>>()
            .join(" · ");
        out.push(extra_chip(
            "fa-rating-set".into(),
            label,
            theme.chip_rating,
            Some(&assets::STAR_FILLED),
            theme,
            |s| s.set_extra(|e| e.rating_set = 0),
        ));
    }
    for fid in &e.folders {
        let fid = *fid;
        let name = state
            .folder(fid)
            .map_or_else(|| format!("folder {}", fid.0), |f| f.name.clone());
        out.push(extra_chip(
            format!("fa-folder-{}", fid.0),
            name,
            theme.chip_folder,
            Some(&assets::FOLDER_SIMPLE),
            theme,
            move |s| s.toggle_filter_folder(fid),
        ));
    }
    match e.has_url {
        Some(true) => out.push(extra_chip(
            "fa-url-has".into(),
            "Has URL".into(),
            theme.chip_type,
            Some(&LINK),
            theme,
            |s| s.set_extra(|e| e.has_url = None),
        )),
        Some(false) => out.push(extra_chip(
            "fa-url-none".into(),
            "No URL".into(),
            theme.chip_type,
            Some(&LINK),
            theme,
            |s| s.set_extra(|e| e.has_url = None),
        )),
        None => {}
    }
    if !e.url_text.is_empty() {
        out.push(extra_chip(
            "fa-url-text".into(),
            format!("URL: {}", e.url_text),
            theme.chip_type,
            Some(&LINK),
            theme,
            |s| s.set_extra(|e| e.url_text.clear()),
        ));
    }
    match e.has_note {
        Some(true) => out.push(extra_chip(
            "fa-note-has".into(),
            "Has note".into(),
            theme.chip_type,
            Some(&NOTE),
            theme,
            |s| s.set_extra(|e| e.has_note = None),
        )),
        Some(false) => out.push(extra_chip(
            "fa-note-none".into(),
            "No note".into(),
            theme.chip_type,
            Some(&NOTE),
            theme,
            |s| s.set_extra(|e| e.has_note = None),
        )),
        None => {}
    }
    if !e.note_text.is_empty() {
        out.push(extra_chip(
            "fa-note-text".into(),
            format!("Note: {}", e.note_text),
            theme.chip_type,
            Some(&NOTE),
            theme,
            |s| s.set_extra(|e| e.note_text.clear()),
        ));
    }
    if !e.exif.camera_text.trim().is_empty() {
        out.push(extra_chip(
            "fa-exif-camera".into(),
            format!("Camera: {}", e.exif.camera_text.trim()),
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.camera = TextEdit::default();
                s.set_extra(|e| e.exif.camera_text.clear());
            },
        ));
    }
    if !e.exif.lens_text.trim().is_empty() {
        out.push(extra_chip(
            "fa-exif-lens".into(),
            format!("Lens: {}", e.exif.lens_text.trim()),
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.lens = TextEdit::default();
                s.set_extra(|e| e.exif.lens_text.clear());
            },
        ));
    }
    if !e.exif.iso.is_unbounded() {
        let label = match (e.exif.iso.min, e.exif.iso.max) {
            (Some(a), Some(b)) if a == b => format!("ISO {a}"),
            (Some(a), Some(b)) => format!("ISO {a}–{b}"),
            (Some(a), None) => format!("ISO ≥ {a}"),
            (None, Some(b)) => format!("ISO ≤ {b}"),
            (None, None) => String::new(),
        };
        out.push(extra_chip(
            "fa-exif-iso".into(),
            label,
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.iso_min = TextEdit::default();
                s.filter_ui.exif_edits.iso_max = TextEdit::default();
                s.set_extra(|e| e.exif.iso = Span::default());
            },
        ));
    }
    if !e.exif.aperture.is_unbounded() {
        let label = match (e.exif.aperture.min, e.exif.aperture.max) {
            (Some(a), Some(b)) if (a - b).abs() < 0.01 => format!("f/{a:.1}"),
            (Some(a), Some(b)) => format!("f/{a:.1}–f/{b:.1}"),
            (Some(a), None) => format!("≥ f/{a:.1}"),
            (None, Some(b)) => format!("≤ f/{b:.1}"),
            (None, None) => String::new(),
        };
        out.push(extra_chip(
            "fa-exif-aperture".into(),
            label,
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.aperture_min = TextEdit::default();
                s.filter_ui.exif_edits.aperture_max = TextEdit::default();
                s.set_extra(|e| e.exif.aperture = Span::default());
            },
        ));
    }
    if !e.exif.focal_length_mm.is_unbounded() {
        let label = match (e.exif.focal_length_mm.min, e.exif.focal_length_mm.max) {
            (Some(a), Some(b)) if (a - b).abs() < 0.1 => format!("{a:.0} mm"),
            (Some(a), Some(b)) => format!("{a:.0}–{b:.0} mm"),
            (Some(a), None) => format!("≥ {a:.0} mm"),
            (None, Some(b)) => format!("≤ {b:.0} mm"),
            (None, None) => String::new(),
        };
        out.push(extra_chip(
            "fa-exif-focal".into(),
            label,
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.focal_min = TextEdit::default();
                s.filter_ui.exif_edits.focal_max = TextEdit::default();
                s.set_extra(|e| e.exif.focal_length_mm = Span::default());
            },
        ));
    }
    if !e.exif.exposure_secs.is_unbounded() {
        let fmt = |s: f64| {
            phoenix_media::exif_meta::format_exposure_secs(s).unwrap_or_else(|| format!("{s:.4} s"))
        };
        let label = match (e.exif.exposure_secs.min, e.exif.exposure_secs.max) {
            (Some(a), Some(b)) if (a - b).abs() < 1e-6 => format!("Shutter {}", fmt(a)),
            (Some(a), Some(b)) => format!("Shutter {}–{}", fmt(a), fmt(b)),
            (Some(a), None) => format!("Shutter ≥ {}", fmt(a)),
            (None, Some(b)) => format!("Shutter ≤ {}", fmt(b)),
            (None, None) => String::new(),
        };
        out.push(extra_chip(
            "fa-exif-shutter".into(),
            label,
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.shutter_min = TextEdit::default();
                s.filter_ui.exif_edits.shutter_max = TextEdit::default();
                s.set_extra(|e| e.exif.exposure_secs = Span::default());
            },
        ));
    }
    if let Some(has_gps) = e.exif.has_gps {
        out.push(extra_chip(
            "fa-exif-gps".into(),
            if has_gps { "Has GPS" } else { "No GPS" }.into(),
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.has_gps = None;
                s.set_extra(|e| e.exif.has_gps = None);
            },
        ));
    }
    if let Some(bbox) = e.exif.gps_bbox {
        out.push(extra_chip(
            "fa-exif-bbox".into(),
            format!(
                "Area: {:.2},{:.2}–{:.2},{:.2}",
                bbox.min_lat, bbox.min_lon, bbox.max_lat, bbox.max_lon
            ),
            theme.chip_type,
            Some(&CAMERA),
            theme,
            |s| {
                s.filter_ui.exif_edits.gps_bbox = None;
                s.set_extra(|e| e.exif.gps_bbox = None);
            },
        ));
    }
    if let Some(sim) = &e.similar {
        out.push(extra_chip(
            "fa-similar".into(),
            format!("Similar to {}", sim.label),
            theme.accent,
            Some(&IMAGE_SEARCH),
            theme,
            |s| s.clear_image_search(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ActiveView, TagDisplayInfo};
    use phoenix_core::Folder;

    fn tagged_state() -> DesktopState {
        let mut s = DesktopState::default();
        for (id, name, group) in [
            (1, "kyoto", "places"),
            (2, "kyoto night", "places"),
            (3, "night", "time"),
            (4, "autumn", "time"),
            (5, "street kyoto", "places"),
        ] {
            s.tag_catalog.insert(
                TagId(id),
                TagDisplayInfo {
                    name: name.to_string(),
                    group: group.to_string(),
                },
            );
        }
        s
    }

    #[test]
    fn the_tag_filter_keeps_one_home_and_supports_include_exclude_any_all() {
        let mut s = tagged_state();
        assert_eq!(s.tag_filter_mark(TagId(1)), None);
        s.tag_filter_toggle_include(TagId(1));
        s.tag_filter_toggle_include(TagId(3));
        s.tag_filter_toggle_exclude(TagId(4));
        assert_eq!(
            s.filter.tags,
            vec![
                TagPredicate::Has(TagId(1)),
                TagPredicate::Has(TagId(3)),
                TagPredicate::Not(TagId(4))
            ],
            "all: each include is its own predicate"
        );
        assert_eq!(s.tag_filter_mark(TagId(1)), Some(TagMark::Include));
        assert_eq!(s.tag_filter_mark(TagId(4)), Some(TagMark::Exclude));
        s.tag_filter_set_any(true);
        assert_eq!(
            s.filter.tags,
            vec![
                TagPredicate::AnyOf(vec![TagId(1), TagId(3)]),
                TagPredicate::Not(TagId(4))
            ]
        );
        assert!(s.tag_filter_parts().2, "any survives a re-read");
        // Switching a mark moves the tag between the lists.
        s.tag_filter_toggle_exclude(TagId(1));
        assert_eq!(s.tag_filter_mark(TagId(1)), Some(TagMark::Exclude));
        s.tag_filter_toggle_include(TagId(1));
        assert_eq!(s.tag_filter_mark(TagId(1)), Some(TagMark::Include));
        s.tag_filter_toggle_include(TagId(1));
        assert_eq!(s.tag_filter_mark(TagId(1)), None);
        s.tag_filter_clear();
        assert!(s.filter.tags.is_empty());
        // The Untagged predicate is not touched by include / exclude edits.
        s.filter.tags.push(TagPredicate::Untagged);
        s.tag_filter_toggle_include(TagId(2));
        assert!(s.filter.tags.contains(&TagPredicate::Untagged));
    }

    #[test]
    fn the_tag_picker_ranks_exact_then_prefix_then_substring_and_stays_small() {
        let mut s = tagged_state();
        s.filter_ui.tag_edit = TextEdit::new("kyoto");
        s.refresh_filter_tag_rows();
        let names: Vec<&str> = s
            .filter_ui
            .tag_rows
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["kyoto", "kyoto night", "street kyoto"]);
        s.filter_ui.tag_edit = TextEdit::new("zzz");
        s.refresh_filter_tag_rows();
        assert!(s.filter_ui.tag_rows.is_empty());
        // A huge vocabulary never produces more rows than a screenful.
        for id in 100..12_100u32 {
            s.tag_catalog.insert(
                TagId(id),
                TagDisplayInfo {
                    name: format!("tag {id}"),
                    group: String::new(),
                },
            );
        }
        s.filter_ui.tag_edit = TextEdit::new("tag");
        // Warm the cached pre-folded tag index once, then guard warm keystrokes against a full
        // lowercase-and-sort pass over 12k tags: if per-keystroke sorting or re-folding ever
        // returns, the warm call approaches or exceeds the reference time instead of staying well
        // below it.
        s.refresh_filter_tag_rows();
        let names: Vec<String> = s.tag_catalog.values().map(|t| t.name.clone()).collect();
        let sample = crate::perf_guard::assert_fast(
            "12k tags rank quickly on warm keystrokes",
            std::time::Duration::ZERO,
            0.5,
            5,
            || {
                let mut hits: Vec<String> = names
                    .iter()
                    .map(|name| name.to_lowercase())
                    .filter(|name| name.contains("tag"))
                    .collect();
                hits.sort();
                crate::perf_guard::keep(hits);
            },
            || s.refresh_filter_tag_rows(),
        );
        assert!(s.filter_ui.tag_rows.len() <= PICKER_ROWS);
        // Record warm median latencies for 12k tags (non-empty and empty queries).
        let measure_median = |state: &mut DesktopState, query: &str| {
            state.filter_ui.tag_edit = TextEdit::new(query);
            state.refresh_filter_tag_rows(); // warm
            let mut times = Vec::with_capacity(11);
            for _ in 0..11 {
                let start = std::time::Instant::now();
                state.refresh_filter_tag_rows();
                times.push(start.elapsed());
            }
            times.sort();
            times[times.len() / 2]
        };
        let non_empty_med = measure_median(&mut s, "tag");
        let empty_med = measure_median(&mut s, "");
        eprintln!(
            "[tag-picker-12k] warm non-empty median={:?}, empty median={:?} (guard op={:?} vs ref={:?}, ratio={:.3}x)",
            non_empty_med,
            empty_med,
            sample.op,
            sample.reference,
            sample.ratio()
        );
        s.filter_ui.tag_edit = TextEdit::default();
        s.refresh_filter_tag_rows();
        assert_eq!(s.filter_ui.tag_rows.len(), PICKER_ROWS);
    }

    #[test]
    fn the_tag_picker_four_tier_ranking_word_separators_and_tie_breaking() {
        let mut s = DesktopState::default();
        let entries: &[(u32, &str, &str, u32)] = &[
            // Exact (same lower, original-case tie-break: "Cat" < "cat")
            (1, "cat", "Animals", 5),
            (2, "Cat", "Animals", 5),
            // Prefix (higher usage count beats lower even when name sorts later)
            (3, "category", "Meta", 2),
            (4, "caterpillar", "Animals", 200_000),
            // WordStart with all four separators: ' ', '_', '-', ':'
            (5, "black cat", "Animals", 10),
            (6, "big_cat", "Animals", 10),
            (7, "wild-cat", "Animals", 10),
            (8, "animal:cat", "Animals", 10),
            // Substring (non-word-start) with huge usage count must never outrank higher tiers
            (9, "education", "Study", 500_000),
            (10, "scattered", "Misc", 1),
            // Non-match
            (11, "dog", "Animals", 999_999),
        ];
        let mut usage = std::collections::HashMap::new();
        for &(id, name, group, count) in entries {
            s.tag_catalog.insert(
                TagId(id),
                TagDisplayInfo {
                    name: name.into(),
                    group: group.into(),
                },
            );
            usage.insert(TagId(id), count);
        }
        s.filter_ui.tag_usage = std::sync::Arc::new(usage);

        // Non-empty query (trimmed + case-folded).
        s.filter_ui.tag_edit = TextEdit::new("  CAT  ");
        s.refresh_filter_tag_rows();
        let names: Vec<&str> = s
            .filter_ui
            .tag_rows
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                // Exact: equal count -> original case ASCII order ("Cat" < "cat")
                "Cat",
                "cat",
                // Prefix: 200_000 > 2
                "caterpillar",
                "category",
                // WordStart (':', '_', ' ', '-'): equal count 10 -> original name ascending
                "animal:cat",
                "big_cat",
                "black cat",
                "wild-cat",
                // Substring: 500_000 > 1 (never crosses into WordStart or Exact!)
                "education",
                "scattered",
            ]
        );
        assert_eq!(s.filter_ui.tag_rows[2].count, 200_000);
        assert_eq!(s.filter_ui.tag_rows[8].group, "Study");

        // Empty / whitespace query returns usage-descending then original-name-ascending.
        s.filter_ui.tag_edit = TextEdit::new("   ");
        s.refresh_filter_tag_rows();
        let empty_names: Vec<&str> = s
            .filter_ui
            .tag_rows
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            empty_names,
            vec![
                "dog",
                "education",
                "caterpillar",
                "animal:cat",
                "big_cat",
                "black cat",
                "wild-cat",
                "Cat",
                "cat",
                "category",
                "scattered",
            ]
        );
    }

    #[test]
    fn the_tag_picker_index_cache_invalidates_on_catalog_revision_and_usage_changes() {
        let mut s = tagged_state();
        s.filter_ui.tag_edit = TextEdit::new("kyoto");
        s.refresh_filter_tag_rows();
        let ptr_initial =
            std::sync::Arc::as_ptr(&s.filter_ui.tag_index.as_ref().expect("index built").1);

        // Another keystroke reuses the exact same cached Arc without rebuilding.
        s.filter_ui.tag_edit = TextEdit::new("kyo");
        s.refresh_filter_tag_rows();
        let ptr_warm =
            std::sync::Arc::as_ptr(&s.filter_ui.tag_index.as_ref().expect("index cached").1);
        assert_eq!(ptr_initial, ptr_warm, "warm keystrokes reuse cached index");

        // 1. Adding a tag (catalog_len changes) invalidates the cache.
        s.tag_catalog.insert(
            TagId(99),
            TagDisplayInfo {
                name: "kyoto shrine".into(),
                group: "Places".into(),
            },
        );
        s.refresh_filter_tag_rows();
        assert!(
            s.filter_ui.tag_rows.iter().any(|r| r.id == TagId(99)),
            "new tag appears after catalog length changes"
        );

        // 2. Renaming a tag in-place (same catalog_len) with tags_browser_rev bump invalidates.
        s.tag_catalog.get_mut(&TagId(99)).unwrap().name = "kyoto temple".into();
        s.tags_browser_rev += 1;
        s.refresh_filter_tag_rows();
        let renamed = s
            .filter_ui
            .tag_rows
            .iter()
            .find(|r| r.id == TagId(99))
            .expect("renamed tag");
        assert_eq!(renamed.name, "kyoto temple");

        // 3. Replacing tag_usage (even with the same or different length) invalidates and re-ranks.
        s.filter_ui.tag_usage = std::sync::Arc::new(std::collections::HashMap::from([
            (TagId(99), 42),
            (TagId(2), 1),
        ]));
        s.filter_ui.tag_edit = TextEdit::default();
        s.refresh_filter_tag_rows();
        assert_eq!(s.filter_ui.tag_rows[0].id, TagId(99));
        assert_eq!(s.filter_ui.tag_rows[0].count, 42);
    }

    #[test]
    fn typing_in_the_tag_picker_reuses_the_counts_cached_when_it_opened() {
        let mut s = tagged_state();
        // The counts a (worker-thread) count delivered when the picker opened.
        s.filter_ui.tag_usage = std::sync::Arc::new(std::collections::HashMap::from([
            (TagId(1), 777),
            (TagId(2), 5),
        ]));
        for typed in ["k", "ky", "kyo", "kyot", "kyoto"] {
            s.filter_ui.tag_edit = TextEdit::new(typed);
            s.refresh_filter_tag_rows();
            let row = s
                .filter_ui
                .tag_rows
                .iter()
                .find(|r| r.id == TagId(1))
                .expect("kyoto row");
            assert_eq!(row.count, 777, "keystroke {typed:?} must not recount");
        }
        // The empty box ranks by those counts, most used first.
        s.filter_ui.tag_edit = TextEdit::default();
        s.refresh_filter_tag_rows();
        assert_eq!(s.filter_ui.tag_rows[0].id, TagId(1));
        assert_eq!(s.filter_ui.tag_rows[1].id, TagId(2));
    }

    #[test]
    fn an_any_group_mixed_with_required_tags_is_not_read_as_any_of_everything() {
        let mut s = tagged_state();
        s.filter.tags = vec![
            TagPredicate::Has(TagId(1)),
            TagPredicate::AnyOf(vec![TagId(2), TagId(3)]),
        ];
        let (includes, _, any) = s.tag_filter_parts();
        assert_eq!(includes.len(), 3);
        assert!(!any, "Has(a) + AnyOf(b, c) is not `any of a, b, c`");
        // A plain any-of group still reads as Any.
        s.filter.tags = vec![TagPredicate::AnyOf(vec![TagId(2), TagId(3)])];
        assert!(s.tag_filter_parts().2);
    }

    fn folder(id: u32, parent: Option<u32>, name: &str, count: u32) -> Folder {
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
            item_count: count,
            eagle_extra_json: None,
        }
    }

    #[test]
    fn the_folder_picker_searches_every_folder_and_shows_the_path() {
        let mut s = DesktopState {
            folders: vec![
                folder(1, None, "Photography", 900),
                folder(2, Some(1), "Travel", 300),
                folder(3, Some(2), "Kyoto", 120),
                folder(4, None, "Kyoto Reference", 20),
            ],
            ..DesktopState::default()
        };
        s.refresh_filter_folder_rows();
        let top: Vec<&str> = s
            .filter_ui
            .folder_rows
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            top,
            vec!["Photography", "Kyoto Reference"],
            "empty search lists top-level folders"
        );
        s.filter_ui.folder_edit = TextEdit::new("kyoto");
        s.refresh_filter_folder_rows();
        let hits = &s.filter_ui.folder_rows;
        assert_eq!(hits[0].name, "Kyoto", "exact name first");
        assert_eq!(hits[0].path, "Travel / Photography");
        assert_eq!(hits.len(), 2);
        s.toggle_filter_folder(FolderId(3));
        assert_eq!(s.extra.folders, vec![FolderId(3)]);
        s.toggle_filter_folder(FolderId(3));
        assert!(s.extra.folders.is_empty());
    }

    #[test]
    fn range_inputs_parse_apply_and_keep_the_last_good_value_on_a_typo() {
        let mut s = DesktopState::default();
        s.filter_ui.min_edit = TextEdit::new("500 KB");
        s.filter_ui.max_edit = TextEdit::new("2 MB");
        s.apply_size_edits();
        assert_eq!(
            s.extra.size_bytes,
            Span {
                min: Some(500_000),
                max: Some(2_000_000)
            }
        );
        s.filter_ui.max_edit = TextEdit::new("2 qq");
        s.apply_size_edits();
        assert_eq!(
            s.extra.size_bytes.max,
            Some(2_000_000),
            "a typo changes nothing"
        );
        s.filter_ui.max_edit = TextEdit::default();
        s.apply_size_edits();
        assert_eq!(
            s.extra.size_bytes,
            Span {
                min: Some(500_000),
                max: None
            }
        );

        s.filter_ui.w_min_edit = TextEdit::new("1920");
        s.filter_ui.h_max_edit = TextEdit::new("1080");
        s.apply_dimension_edits();
        assert_eq!(s.extra.width.min, Some(1920));
        assert_eq!(s.extra.height.max, Some(1080));

        s.filter_ui.min_edit = TextEdit::new("1:30");
        s.filter_ui.max_edit = TextEdit::new("120");
        s.apply_duration_edits();
        assert_eq!(
            s.extra.duration_ms,
            Span {
                min: Some(90_000),
                max: Some(120_000)
            }
        );

        s.orientation_filter = Some(OrientationFilter::Square);
        s.filter_ui.ratio_min_edit = TextEdit::new("16:9");
        s.apply_ratio_edits();
        assert_eq!(
            s.orientation_filter, None,
            "a custom ratio replaces the shape preset"
        );
        assert!(
            s.extra
                .ratio
                .is_some_and(|r| r.min.is_some_and(|m| (m - 1.777).abs() < 0.01))
        );

        s.filter_ui.from_edit = TextEdit::new("2026-01-01");
        s.filter_ui.to_edit = TextEdit::new("2026-01-31");
        s.apply_date_edits(FilterKind::DateAdded);
        assert_eq!(
            s.extra.added.map(|t| t.label()),
            Some("2026-01-01 – 2026-01-31".to_string())
        );
        s.filter_ui.to_edit = TextEdit::new("2025-12-01");
        s.apply_date_edits(FilterKind::DateAdded);
        assert!(s.extra.added.is_some(), "a reversed range is ignored");
        s.filter_ui.from_edit = TextEdit::default();
        s.filter_ui.to_edit = TextEdit::default();
        s.apply_date_edits(FilterKind::DateAdded);
        assert!(s.extra.added.is_none(), "empty inputs clear it");
        assert!(s.extra.has_predicates());
        s.clear_filter_criteria();
        assert!(!s.extra.has_predicates(), "Reset clears every extra filter");
    }

    #[test]
    fn colour_exact_ratings_and_types_edit_the_filter_state() {
        let mut s = DesktopState::default();
        s.filter_ui.hex_edit = TextEdit::new("#FF8000");
        s.filter_ui.tolerance = 40;
        s.active_color_filter = Some(ColorFilterBucket::Red);
        s.apply_hex_edit();
        assert_eq!(
            s.extra.custom_color,
            Some(CustomColor {
                r: 255,
                g: 128,
                b: 0,
                tolerance: 40
            })
        );
        assert_eq!(
            s.active_color_filter, None,
            "a custom colour replaces the named hue"
        );
        s.step_color_tolerance(-100);
        assert_eq!(s.extra.custom_color.map(|c| c.tolerance), Some(0));
        s.step_color_tolerance(30);
        assert_eq!(s.extra.custom_color.map(|c| c.tolerance), Some(30));
        s.filter_ui.hex_edit = TextEdit::new("#zzz");
        s.apply_hex_edit();
        assert_eq!(
            s.extra.custom_color.map(|c| c.tolerance),
            Some(30),
            "bad hex is ignored"
        );

        s.toggle_filter_rating(0);
        s.toggle_filter_rating(5);
        assert_eq!(s.extra.rating_set, 0b10_0001);
        s.toggle_filter_rating(0);
        assert_eq!(s.extra.rating_set, 0b10_0000);

        s.toggle_filter_kind(MediaKind::Video);
        s.toggle_filter_extension("png");
        s.toggle_filter_extension("PNG");
        assert_eq!(s.filter.kinds, vec![MediaKind::Video]);
        assert!(
            s.filter.extensions.is_empty(),
            "extensions toggle case-insensitively"
        );
    }

    #[test]
    fn opening_a_popover_seeds_its_inputs_and_a_second_press_closes_it() {
        let mut s = DesktopState::default();
        s.extra.size_bytes = Span {
            min: Some(1_500_000),
            max: None,
        };
        s.open_filter_popover(FilterKind::Size, "filter-chip-add");
        assert!(s.filter_popover_open);
        assert_eq!(s.filter_ui.min_edit.text, "1.5 MB");
        s.open_filter_popover(FilterKind::Size, "filter-chip-add");
        assert!(!s.filter_popover_open);
        s.filter_ui.menu = Some(crate::header_menus::HeaderMenu::View);
        s.open_filter_popover(FilterKind::Tags, "filter-chip-taglist");
        assert_eq!(
            s.filter_ui.menu, None,
            "only one popover family is open at a time"
        );
        let _ = ActiveView::AllItems;
    }

    #[test]
    fn smart_folders_keep_the_extra_filters_but_not_the_scope_or_image_results() {
        use crate::filters::SimilarSet;
        use crate::state::SmartFolderPreset;
        let mut s = tagged_state();
        s.extra.size_bytes.min = Some(1_000_000);
        s.extra.folders = vec![FolderId(3)];
        s.extra.scope.extension = true;
        s.extra.similar = Some(SimilarSet {
            ids: std::sync::Arc::new(vec![1]),
            token: 1,
            label: "x".into(),
        });
        let preset = s.smart_folder_preset_from_current_filter("sf".into(), "Big ones".into());
        assert_eq!(preset.extra.size_bytes.min, Some(1_000_000));
        assert_eq!(preset.extra.folders, vec![FolderId(3)]);
        assert!(!preset.extra.scope.extension, "the scope is a preference");
        assert!(
            preset.extra.similar.is_none(),
            "image results are session state"
        );
        let back = SmartFolderPreset::from_json(&preset.to_json()).expect("round trip");
        assert_eq!(back.extra, preset.extra);
        let old = serde_json::json!({"id": "a", "name": "b"});
        assert_eq!(
            SmartFolderPreset::from_json(&old)
                .expect("old preset")
                .extra,
            ExtraQuery::default(),
            "presets saved before extra filters still load"
        );
        s.smart_folders.push(back);
        s.extra = ExtraQuery::default();
        s.extra.scope.extension = true;
        s.apply_smart_folder("sf");
        assert_eq!(s.extra.size_bytes.min, Some(1_000_000));
        assert!(
            s.extra.scope.extension,
            "opening a smart folder keeps the chosen scope"
        );
    }

    #[test]
    fn field_keys_list_every_filter_text_input() {
        let src = include_str!("filter_ui.rs");
        let mut found = Vec::new();
        for (at, _) in src.match_indices("field(") {
            let before = src[..at].chars().next_back().unwrap_or(' ');
            if before.is_alphanumeric() || before == '_' || src[..at].ends_with("fn ") {
                continue;
            }
            let window = String::from_utf8_lossy(&src.as_bytes()[at..(at + 80).min(src.len())]);
            if let Some(start) = window.find('"') {
                let rest = &window[start + 1..];
                let key = &rest[..rest.find('"').unwrap_or(0)];
                if key.starts_with("filter-") {
                    found.push(key.to_string());
                }
            }
        }
        assert!(found.len() >= 12, "the scan found {found:?}");
        for key in found {
            assert!(
                FIELD_KEYS.contains(&key.as_str()),
                "{key} is missing from FIELD_KEYS"
            );
        }
    }

    #[test]
    fn editing_a_mixed_tag_filter_changes_only_the_tag_it_names() {
        let mut s = DesktopState::default();
        let mixed = vec![
            TagPredicate::Has(TagId(1)),
            TagPredicate::AnyOf(vec![TagId(2), TagId(3)]),
            TagPredicate::Not(TagId(9)),
        ];
        s.filter.tags = mixed.clone();
        assert!(s.tag_filter_is_mixed());
        // Adding a tag keeps "1 and (2 or 3)" exactly as it was and requires the new one too.
        s.tag_filter_toggle_include(TagId(5));
        assert_eq!(
            s.filter.tags,
            vec![
                mixed[0].clone(),
                mixed[1].clone(),
                mixed[2].clone(),
                TagPredicate::Has(TagId(5))
            ]
        );
        // Removing one member of the any-of group narrows only that group.
        s.tag_filter_toggle_include(TagId(2));
        assert_eq!(
            s.filter.tags,
            vec![
                TagPredicate::Has(TagId(1)),
                TagPredicate::Has(TagId(3)),
                TagPredicate::Not(TagId(9)),
                TagPredicate::Has(TagId(5))
            ]
        );
        assert!(!s.tag_filter_is_mixed(), "now plain all-of");
        // Excluding a member of a mixed filter leaves the rest of the structure alone.
        s.filter.tags = mixed;
        s.tag_filter_toggle_exclude(TagId(1));
        assert_eq!(
            s.filter.tags,
            vec![
                TagPredicate::AnyOf(vec![TagId(2), TagId(3)]),
                TagPredicate::Not(TagId(9)),
                TagPredicate::Not(TagId(1))
            ]
        );
        // The any / all switch cannot express a mix: it refuses instead of flattening it.
        s.filter.tags = vec![
            TagPredicate::Has(TagId(1)),
            TagPredicate::AnyOf(vec![TagId(2), TagId(3)]),
        ];
        let before = s.filter.tags.clone();
        s.tag_filter_set_any(true);
        s.tag_filter_set_any(false);
        assert_eq!(s.filter.tags, before);
        assert!(s.status_toast.clone().unwrap().contains("mixes"));
    }

    #[test]
    fn camera_exif_filter_popover_populates_applies_and_emits_removable_chips() {
        let mut s = DesktopState::default();
        s.open_filter_popover(FilterKind::Camera, "filter-chip-camera");
        assert!(s.filter_popover_open);
        assert_eq!(s.filter_ui.kind, FilterKind::Camera);

        s.filter_ui.exif_edits.camera = TextEdit::new("Canon");
        s.filter_ui.exif_edits.lens = TextEdit::new("RF 50");
        s.filter_ui.exif_edits.iso_min = TextEdit::new("400");
        s.filter_ui.exif_edits.iso_max = TextEdit::new("3200");
        s.filter_ui.exif_edits.aperture_max = TextEdit::new("f/2.8");
        s.filter_ui.exif_edits.focal_min = TextEdit::new("50mm");
        s.filter_ui.exif_edits.shutter_max = TextEdit::new("1/250");
        s.apply_exif_edits();

        assert_eq!(s.extra.exif.camera_text, "Canon");
        assert_eq!(s.extra.exif.lens_text, "RF 50");
        assert_eq!(s.extra.exif.iso.min, Some(400));
        assert_eq!(s.extra.exif.iso.max, Some(3200));
        assert!((s.extra.exif.aperture.max.unwrap() - 2.8).abs() < 1e-6);
        assert!((s.extra.exif.focal_length_mm.min.unwrap() - 50.0).abs() < 1e-6);
        assert!((s.extra.exif.exposure_secs.max.unwrap() - 0.004).abs() < 1e-6);

        let theme = PhoenixTheme::studio(true);
        let chips = extra_active_chips(&s, &theme);
        assert_eq!(
            chips.len(),
            6,
            "all 6 active EXIF predicates should emit removable chips"
        );
    }

    #[test]
    fn exact_tag_predicates_survive_toggling_other_tags_and_smart_folder_round_trip() {
        use crate::state::{SmartFolderPreset, TagDisplayInfo};

        let mut s = DesktopState::default();
        for (id, name) in [(1, "Lighting"), (2, "Studio"), (3, "Draft")] {
            s.tag_catalog.insert(
                TagId(id),
                TagDisplayInfo {
                    name: name.into(),
                    group: String::new(),
                },
            );
        }

        // Start with exact include and exact exclude.
        s.filter.tags = vec![
            TagPredicate::HasExact(TagId(1)),
            TagPredicate::NotExact(TagId(3)),
        ];

        // Toggling another tag (Studio) must preserve HasExact(1) and NotExact(3).
        s.tag_filter_toggle_include(TagId(2));
        assert_eq!(
            s.filter.tags,
            vec![
                TagPredicate::HasExact(TagId(1)),
                TagPredicate::Has(TagId(2)),
                TagPredicate::NotExact(TagId(3)),
            ]
        );

        // Save to SmartFolderPreset, round-trip JSON, and re-apply.
        let preset = s.smart_folder_preset_from_current_filter("sf-exact".into(), "Exact".into());
        assert_eq!(preset.exact_tags, vec!["Lighting"]);
        assert_eq!(preset.tags, vec!["Studio"]);
        assert_eq!(preset.exact_excluded_tags, vec!["Draft"]);
        assert!(preset.excluded_tags.is_empty());

        let round_tripped = SmartFolderPreset::from_json(&preset.to_json()).expect("round trip");
        assert_eq!(round_tripped.exact_tags, vec!["Lighting"]);
        assert_eq!(round_tripped.tags, vec!["Studio"]);
        assert_eq!(round_tripped.exact_excluded_tags, vec!["Draft"]);

        s.smart_folders = vec![round_tripped];
        s.filter.tags.clear();
        s.apply_smart_folder("sf-exact");
        assert!(s.filter.tags.contains(&TagPredicate::HasExact(TagId(1))));
        assert!(s.filter.tags.contains(&TagPredicate::Has(TagId(2))));
        assert!(s.filter.tags.contains(&TagPredicate::NotExact(TagId(3))));

        // Tag picker L3: recursive counts override direct usage and invalidate TagIndexKey cache.
        s.filter_ui.tag_usage = std::sync::Arc::new(std::collections::HashMap::from([
            (TagId(1), 1),
            (TagId(2), 4),
        ]));
        s.refresh_filter_tag_rows();
        assert_eq!(s.filter_ui.tag_rows[0].id, TagId(2));
        assert_eq!(s.filter_ui.tag_rows[0].count, 4);

        // Once recursive counts land, parent tag Lighting (count 9) ranks above Studio (count 4).
        s.set_tag_recursive_counts(std::collections::HashMap::from([
            (TagId(1), 9),
            (TagId(2), 4),
        ]));
        s.refresh_filter_tag_rows();
        assert_eq!(s.filter_ui.tag_rows[0].id, TagId(1));
        assert_eq!(s.filter_ui.tag_rows[0].count, 9);

        // Exact-match included tags refuse Any mode cleanly without leaving tag_any desynced.
        s.filter.tags = vec![
            TagPredicate::HasExact(TagId(1)),
            TagPredicate::Has(TagId(2)),
        ];
        s.tag_filter_set_any(true);
        assert!(
            !s.filter_ui.tag_any,
            "Any mode must stay off with exact tags"
        );
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Exact-match")),
            "toast should explain why Any is unavailable: {:?}",
            s.status_toast
        );
        assert_eq!(
            s.filter.tags,
            vec![
                TagPredicate::HasExact(TagId(1)),
                TagPredicate::Has(TagId(2))
            ]
        );

        // `tag_filter_toggle_exact` toggles active includes and excludes in place.
        s.tag_filter_toggle_exact(TagId(1));
        assert_eq!(
            s.filter.tags,
            vec![TagPredicate::Has(TagId(1)), TagPredicate::Has(TagId(2))]
        );
        // Switching to Any mode works once exact includes are gone.
        s.tag_filter_set_any(true);
        assert_eq!(
            s.filter.tags,
            vec![TagPredicate::AnyOf(vec![TagId(1), TagId(2)])]
        );
        // Toggling exact on tag 2 switches back to All mode with Has(1) + HasExact(2).
        s.tag_filter_toggle_exact(TagId(2));
        assert!(!s.filter_ui.tag_any);
        assert_eq!(
            s.filter.tags,
            vec![
                TagPredicate::Has(TagId(1)),
                TagPredicate::HasExact(TagId(2))
            ]
        );
        // Excluded tag toggles between Not and NotExact in place.
        s.tag_filter_toggle_exclude(TagId(3));
        assert!(s.filter.tags.contains(&TagPredicate::Not(TagId(3))));
        s.tag_filter_toggle_exact(TagId(3));
        assert!(s.filter.tags.contains(&TagPredicate::NotExact(TagId(3))));
        s.tag_filter_toggle_exact(TagId(3));
        assert!(s.filter.tags.contains(&TagPredicate::Not(TagId(3))));
    }
}
