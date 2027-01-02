//! Desktop UI state for `phoenix-desktop` — pre-populated with all Wave 3 surface fields
//! so sidebar, header, grid, inspector, viewer, assistant, and command palette workers can
//! implement their views without colliding on `state.rs`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::filters::ExtraQuery;
use phoenix_core::{
    ChangeSet, ChangeSetId, EagleId, Filter, Folder, FolderId, Item, ItemId, MediaKind, SortDir,
    SortKey, TagGroup, TagGroupId, TagId,
};
use phoenix_protocol::ItemSummary;
use rune::TextEdit;

use crate::assets;
use crate::dialogs::Dialog;
use crate::folder_scrub::FolderScrubHub;
use crate::grid::GridViewport;
use crate::grid_layout::{LayoutCache, ScrollGeom, split_scroll};
use crate::item_store::{FIRST_PAINT_ITEMS, ItemStore, QuerySnapshot, StoreUpdate};
use crate::library::{LiveLibrary, LiveQuery, LiveQueryPage, QueryCancel};
use crate::undo::UndoStack;
use crate::video_scrub::ScrubHub;

/// How long a resolved original path (or its absence) is reused by the viewer.
const VIEWER_PATH_TTL: std::time::Duration = std::time::Duration::from_secs(30);

type WorkerJob = Box<dyn FnOnce() + Send>;

/// Single-thread coalescing background worker: at most one OS thread ever runs for a slot,
/// Bounded single-thread FIFO worker for serialized off-thread user mutations (never drops jobs;
/// exits cleanly after 5 seconds of inactivity).
pub struct SerialWorker {
    state: Mutex<(std::collections::VecDeque<WorkerJob>, bool)>,
    wake: Condvar,
    name: &'static str,
}

impl SerialWorker {
    pub fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((std::collections::VecDeque::new(), false)),
            wake: Condvar::new(),
            name,
        })
    }

    pub fn submit(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0.push_back(Box::new(job));
        let should_spawn = !guard.1;
        if should_spawn {
            guard.1 = true;
        }
        self.wake.notify_one();
        drop(guard);
        if should_spawn {
            let worker = Arc::clone(self);
            if std::thread::Builder::new()
                .name(worker.name.into())
                .spawn(move || {
                    loop {
                        let job = {
                            let mut guard = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(j) = guard.0.pop_front() {
                                j
                            } else {
                                let (mut guard, _) = worker
                                    .wake
                                    .wait_timeout(guard, Duration::from_secs(5))
                                    .unwrap_or_else(|e| e.into_inner());
                                match guard.0.pop_front() {
                                    Some(j) => j,
                                    None => {
                                        guard.1 = false;
                                        return;
                                    }
                                }
                            }
                        };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .is_err()
            {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.1 = false;
            }
        }
    }
}

/// submitting a newer job overwrites any unstarted pending job, and the thread exits cleanly
/// after 5 seconds of inactivity. Eliminates unbounded `std::thread::spawn` storms.
pub struct CoalescingWorker {
    state: Mutex<(Option<WorkerJob>, bool)>,
    wake: Condvar,
    name: &'static str,
}

impl CoalescingWorker {
    pub fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((None, false)),
            wake: Condvar::new(),
            name,
        })
    }

    pub fn submit(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = Some(Box::new(job));
        let should_spawn = !guard.1;
        if should_spawn {
            guard.1 = true;
        }
        self.wake.notify_one();
        drop(guard);
        if should_spawn {
            let worker = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name(worker.name.into())
                .spawn(move || {
                    struct RunningGuard {
                        worker: Arc<CoalescingWorker>,
                        armed: bool,
                    }
                    impl Drop for RunningGuard {
                        fn drop(&mut self) {
                            if self.armed {
                                let mut guard =
                                    self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.1 = false;
                            }
                        }
                    }
                    let mut running = RunningGuard {
                        worker: Arc::clone(&worker),
                        armed: true,
                    };
                    loop {
                        let job = {
                            let mut guard = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(j) = guard.0.take() {
                                j
                            } else {
                                let (mut guard, _) = worker
                                    .wake
                                    .wait_timeout(guard, Duration::from_secs(5))
                                    .unwrap_or_else(|e| e.into_inner());
                                match guard.0.take() {
                                    Some(j) => j,
                                    None => {
                                        // Clear under the same lock before returning so a concurrent
                                        // `submit()` can never observe `running == true` on an exiting thread.
                                        guard.1 = false;
                                        running.armed = false;
                                        return;
                                    }
                                }
                            }
                        };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                });
            if spawned.is_err() {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.1 = false;
            }
        }
    }
}

/// Per-folder presentation metadata shown on set cards and sidebar rows.
#[derive(Debug, Clone, Default)]
pub struct FolderDisplayMeta {
    pub cover_path: Option<PathBuf>,
    pub date_label: Option<String>,
    pub newest_item_ms: Option<i64>,
    pub rating: u8,
    pub video_count: u32,
    /// Legacy "creator" flag from the old category → creator → set assumption. Always `false`
    /// from the live library: every folder is just a folder.
    pub is_creator: bool,
    /// Number of direct child folders (same value as `child_count`; kept for older callers).
    pub set_count: u32,
    /// Number of direct child folders.
    pub child_count: u32,
    /// Items filed directly in this folder.
    pub direct_item_count: u32,
    /// Items in this folder plus every descendant folder (sum of folder memberships).
    pub recursive_item_count: u32,
    pub has_direct_items: bool,
    pub has_children: bool,
}

/// Optional folder, subject and similarity metadata for the docked inspector.
#[derive(Debug, Clone, Default)]
pub struct InspectorExtraMeta {
    pub parent_folder: Option<(String, u32)>,
    pub character: Option<(String, u32)>,
    pub series: Option<(String, u32)>,
    pub folder_name: Option<(String, u32)>,
    pub date_label: Option<String>,
    pub similar_paths: Vec<PathBuf>,
    /// Clickable `(ItemId, thumb_path)` pairs matching `similar_paths`, so clicking a similar
    /// thumbnail in the Inspector jumps straight to that item.
    pub similar_items: Vec<(ItemId, PathBuf)>,
    pub similar_more_count: u32,
    pub total_tag_count: u32,
    pub other_tags_label: Option<String>,
    pub provenance_label: Option<String>,
    /// Pre-resolved thumbnail path on disk (computed off the UI thread by the detail worker).
    pub thumb_path: Option<PathBuf>,
    /// Pre-resolved full-resolution path on disk (computed off the UI thread by the detail worker).
    pub original_path: Option<PathBuf>,
    /// Precomputed 24-bin luminance/RGB histogram (computed off the UI thread).
    pub histogram: Option<assets::HistogramBins>,
    /// Precomputed embedded PNG/container metadata rows (read off the UI thread).
    pub embedded_metadata: Vec<(String, String)>,
    /// Precomputed standard EXIF camera metadata (Make, Model, Lens, ISO, Aperture, Shutter, Focal, Date).
    pub camera_exif: Option<phoenix_media::exif_meta::CameraExif>,
    /// The item's comments (regions, timestamps, notes), in order; edits update them in place.
    pub comments: Vec<phoenix_core::ItemComment>,
    /// Extracted on-device OCR text for still images (`None` if not indexed or no text found).
    pub ocr_text: Option<String>,
    /// `true` when `item_ocr` has a persisted record (positive or negative marker) for this item.
    pub ocr_indexed: bool,
}

/// One library's quick tags (the right-click Tag menu): pinned names first, then the most
/// recently used (newest first).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct QuickTags {
    pub pinned: Vec<String>,
    pub recent: Vec<String>,
}

/// How many recently used tags a library remembers for the right-click Tag menu.
pub const RECENT_TAGS: usize = 8;
/// Most tags the right-click Tag menu lists.
pub const QUICK_TAG_ENTRIES: usize = 16;
/// Largest selection whose Tag menu check marks are computed (bigger ones show none).
pub const QUICK_TAG_CHECK_ITEMS: usize = 2_000;

/// Human-readable tag catalog entry (name + group name + color slot).
#[derive(Debug, Clone)]
pub struct TagDisplayInfo {
    pub name: String,
    pub group: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ActiveView {
    #[default]
    SetsGrid,
    /// A folder at any depth: its direct items (and, when `include_subfolders`, everything below).
    SetDetail,
    AllItems,
    /// Duplicate finder results (`DesktopState::duplicate_groups`).
    Duplicates,
    /// PureRef-style Reference Moodboard / Infinite Canvas (`DesktopState::board`).
    Board,
}

/// Grid presentation mode: Eagle-style justified rows of natural aspect ratio (default),
/// uniform grid, masonry columns, or a details list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LayoutMode {
    Grid,
    Masonry,
    List,
    #[default]
    Justified,
}

/// Coarse hue bucket for the filter bar's Color picker (matched against OKLab palette bins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorFilterBucket {
    Red,
    Orange,
    Yellow,
    Green,
    Cyan,
    Blue,
    Purple,
    Pink,
    Monochrome,
}

impl ColorFilterBucket {
    pub const ALL: [ColorFilterBucket; 9] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Cyan,
        Self::Blue,
        Self::Purple,
        Self::Pink,
        Self::Monochrome,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Cyan => "Cyan",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
            Self::Pink => "Pink",
            Self::Monochrome => "Monochrome",
        }
    }

    /// Representative sRGB swatch colour for the picker.
    pub fn swatch_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Red => (239, 68, 68),
            Self::Orange => (249, 140, 40),
            Self::Yellow => (240, 200, 50),
            Self::Green => (74, 190, 100),
            Self::Cyan => (40, 200, 210),
            Self::Blue => (70, 120, 240),
            Self::Purple => (150, 100, 230),
            Self::Pink => (236, 100, 170),
            Self::Monochrome => (140, 140, 148),
        }
    }

    /// Stable persisted name.
    pub fn key(self) -> &'static str {
        match self {
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Cyan => "cyan",
            Self::Blue => "blue",
            Self::Purple => "purple",
            Self::Pink => "pink",
            Self::Monochrome => "monochrome",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.key() == key)
    }

    /// Maps an OKLab hue angle (degrees, `atan2(b, a)`) to a chromatic bucket.
    pub fn from_oklab_hue(hue_deg: f32) -> Self {
        // OKLab hue angles: pure red ~29°, orange ~55°, yellow ~110°, green ~142°, cyan ~195°,
        // blue ~264°, violet ~300°, magenta/pink ~330°.
        match hue_deg.rem_euclid(360.0) {
            h if !(40.0..355.0).contains(&h) => Self::Red,
            h if h < 75.0 => Self::Orange,
            h if h < 115.0 => Self::Yellow,
            h if h < 170.0 => Self::Green,
            h if h < 225.0 => Self::Cyan,
            h if h < 280.0 => Self::Blue,
            h if h < 320.0 => Self::Purple,
            _ => Self::Pink,
        }
    }
}

/// Why a [`DuplicateGroup`] was formed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateReason {
    /// Identical `blake3_hash`.
    ExactHash,
    /// Same `(size_bytes, width, height, ext)`; very likely, not proven, identical.
    SameSizeAndDimensions,
    /// Perceptual hashes within the Similar mode's Hamming radius: resized, re-encoded or
    /// recompressed copies of one image.
    Similar,
}

impl DuplicateReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::ExactHash => "Identical content",
            Self::SameSizeAndDimensions => "Same size & dimensions",
            Self::Similar => "Visually similar",
        }
    }
}

/// How the Duplicate Finder groups files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DuplicateMode {
    /// Identical content hash, then same size + dimensions + extension.
    #[default]
    Identical,
    /// Perceptual-hash clusters at the given sensitivity.
    Similar(DuplicateSensitivity),
}

/// How far apart two images' perceptual hashes may be to count as similar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DuplicateSensitivity {
    /// Resized and re-encoded copies only.
    Strict,
    /// Also heavier compression and light edits.
    #[default]
    Balanced,
    /// Also crops and stronger edits (more false matches).
    Loose,
}

impl DuplicateSensitivity {
    pub const ALL: [Self; 3] = [Self::Strict, Self::Balanced, Self::Loose];

    /// The Hamming radius handed to the clustering.
    pub fn max_distance(self) -> u32 {
        match self {
            Self::Strict => phoenix_media::hash::NEAR_DUPLICATE_STRICT,
            Self::Balanced => phoenix_media::hash::NEAR_DUPLICATE_BALANCED,
            Self::Loose => phoenix_media::hash::NEAR_DUPLICATE_LOOSE,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Strict => "Strict",
            Self::Balanced => "Balanced",
            Self::Loose => "Loose",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DuplicateMember {
    pub id: ItemId,
    pub name: String,
    pub ext: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub created_at_ms: i64,
    pub thumb_path: Option<PathBuf>,
    pub original_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DuplicateGroup {
    /// Stable key (member ids joined by `-`).
    pub key: String,
    pub reason: DuplicateReason,
    pub members: Vec<DuplicateMember>,
}

/// Where the user was: pushed/popped by the back/forward buttons.
#[derive(Debug, Clone, PartialEq)]
pub struct NavSnapshot {
    pub active_view: ActiveView,
    pub active_folder: Option<FolderId>,
    pub include_subfolders: bool,
    pub search_query: String,
    pub untagged_only: bool,
    pub unsorted_only: bool,
    pub trash_view: bool,
    pub active_smart_folder: Option<String>,
    pub active_board_id: Option<String>,
    pub active_tag_group: Option<TagGroupId>,
    pub filter: Filter,
    pub extra: crate::filters::ExtraQuery,
    pub active_color_filter: Option<ColorFilterBucket>,
    pub orientation_filter: Option<OrientationFilter>,
}

const NAV_HISTORY_LIMIT: usize = 100;

/// Aspect-ratio orientation filter (Eagle shape filter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrientationFilter {
    Portrait,
    Landscape,
    Square,
}

/// Saved Smart Folder filter preset (Eagle Smart Folders).
#[derive(Debug, Clone)]
pub struct SmartFolderPreset {
    pub id: String,
    pub name: String,
    pub min_rating: Option<u8>,
    pub unseen_only: bool,
    pub favourites_only: bool,
    pub kinds: Vec<MediaKind>,
    pub orientation: Option<OrientationFilter>,
    pub color: Option<ColorFilterBucket>,
    pub extensions: Vec<String>,
    /// Required tags, stored by name so presets survive tag id changes (resolved on apply).
    pub tags: Vec<String>,
    /// Excluded tags (items carrying any of them are left out), by name.
    pub excluded_tags: Vec<String>,
    /// Required exact-only tags (direct assignments without descendants), stored by name.
    pub exact_tags: Vec<String>,
    /// Excluded exact-only tags (direct assignments without descendants), stored by name.
    pub exact_excluded_tags: Vec<String>,
    /// The required tags combine with "any" (at least one) instead of "all".
    pub tags_any: bool,
    /// The tag filter includes the "no tags" predicate.
    pub tag_untagged: bool,
    /// OKLab palette bins of a color filter.
    pub oklab_bins: Vec<u8>,
    pub search_query: String,
    pub untagged_only: bool,
    pub unsorted_only: bool,
    /// Date, size, resolution, duration, ratio, notes / URL, folder and custom-colour filters.
    pub extra: crate::filters::ExtraQuery,
}

impl SmartFolderPreset {
    /// A preset with only a name and id set.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            min_rating: None,
            unseen_only: false,
            favourites_only: false,
            kinds: Vec::new(),
            orientation: None,
            color: None,
            extensions: Vec::new(),
            tags: Vec::new(),
            excluded_tags: Vec::new(),
            exact_tags: Vec::new(),
            exact_excluded_tags: Vec::new(),
            tags_any: false,
            tag_untagged: false,
            oklab_bins: Vec::new(),
            search_query: String::new(),
            untagged_only: false,
            unsorted_only: false,
            extra: crate::filters::ExtraQuery::default(),
        }
    }

    /// Persisted JSON form (stored in `schema_meta`).
    pub fn to_json(&self) -> serde_json::Value {
        let kinds: Vec<&str> = self.kinds.iter().map(|k| k.as_str()).collect();
        let orientation = self.orientation.map(|o| match o {
            OrientationFilter::Portrait => "portrait",
            OrientationFilter::Landscape => "landscape",
            OrientationFilter::Square => "square",
        });
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "min_rating": self.min_rating,
            "unseen_only": self.unseen_only,
            "favourites_only": self.favourites_only,
            "kinds": kinds,
            "orientation": orientation,
            "color": self.color.map(ColorFilterBucket::key),
            "extensions": self.extensions,
            "tags": self.tags,
            "excluded_tags": self.excluded_tags,
            "exact_tags": self.exact_tags,
            "exact_excluded_tags": self.exact_excluded_tags,
            "tags_any": self.tags_any,
            "tag_untagged": self.tag_untagged,
            "oklab_bins": self.oklab_bins,
            "search_query": self.search_query,
            "untagged_only": self.untagged_only,
            "unsorted_only": self.unsorted_only,
            "extra": serde_json::to_value(&self.extra).unwrap_or(serde_json::Value::Null),
        })
    }

    /// Parses [`Self::to_json`] output; `None` when `id` or `name` is missing.
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let id = v.get("id")?.as_str()?.to_string();
        let name = v.get("name")?.as_str()?.to_string();
        let mut saw_font_kind = false;
        let kinds: Vec<MediaKind> = v
            .get("kinds")
            .and_then(|k| k.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|k| {
                        let raw = k.as_str()?;
                        if raw.eq_ignore_ascii_case("font") || raw.eq_ignore_ascii_case("fonts") {
                            saw_font_kind = true;
                            None
                        } else {
                            MediaKind::from_canonical_str(raw)
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut extensions: Vec<String> = v
            .get("extensions")
            .and_then(|e| e.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|e| e.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if saw_font_kind {
            if !kinds.is_empty() {
                return None;
            }
            if extensions.is_empty() {
                extensions = phoenix_core::ingest::FONT_EXTENSIONS
                    .iter()
                    .map(|e| (*e).to_string())
                    .collect();
            } else {
                extensions.retain(|e| phoenix_core::ingest::is_font_ext(e));
                if extensions.is_empty() {
                    return None;
                }
            }
        }
        Some(Self {
            id,
            name,
            min_rating: v
                .get("min_rating")
                .and_then(|r| r.as_u64())
                .map(|r| r.min(5) as u8),
            unseen_only: v
                .get("unseen_only")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            favourites_only: v
                .get("favourites_only")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            kinds,
            orientation: v
                .get("orientation")
                .and_then(|o| o.as_str())
                .and_then(|o| match o {
                    "portrait" => Some(OrientationFilter::Portrait),
                    "landscape" => Some(OrientationFilter::Landscape),
                    "square" => Some(OrientationFilter::Square),
                    _ => None,
                }),
            color: v
                .get("color")
                .and_then(|c| c.as_str())
                .and_then(ColorFilterBucket::from_key),
            extensions,
            tags: v
                .get("tags")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            excluded_tags: v
                .get("excluded_tags")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            exact_tags: v
                .get("exact_tags")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            exact_excluded_tags: v
                .get("exact_excluded_tags")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            tags_any: v.get("tags_any").and_then(|b| b.as_bool()).unwrap_or(false),
            tag_untagged: v
                .get("tag_untagged")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            oklab_bins: v
                .get("oklab_bins")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.as_u64().and_then(|b| u8::try_from(b).ok()))
                        .collect()
                })
                .unwrap_or_default(),
            search_query: v
                .get("search_query")
                .and_then(|q| q.as_str())
                .unwrap_or_default()
                .to_string(),
            untagged_only: v
                .get("untagged_only")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            unsorted_only: v
                .get("unsorted_only")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            extra: v
                .get("extra")
                .and_then(|e| serde_json::from_value(e.clone()).ok())
                .unwrap_or_default(),
        })
    }

    /// A one-line human summary of every criterion (Smart Folder editor / tooltips).
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(r) = self.min_rating {
            parts.push(format!("{r}★+"));
        }
        if self.favourites_only {
            parts.push("favourites".into());
        }
        if self.unseen_only {
            parts.push("unseen".into());
        }
        for k in &self.kinds {
            parts.push(
                match k {
                    MediaKind::Image => "images",
                    MediaKind::AnimatedImage => "animated",
                    MediaKind::Video => "videos",
                    MediaKind::Other => "files",
                }
                .into(),
            );
        }
        if let Some(o) = self.orientation {
            parts.push(
                match o {
                    OrientationFilter::Portrait => "portrait",
                    OrientationFilter::Landscape => "landscape",
                    OrientationFilter::Square => "square",
                }
                .into(),
            );
        }
        if let Some(c) = self.color {
            parts.push(format!("color {}", c.key()));
        }
        if !self.oklab_bins.is_empty() {
            parts.push(format!("{} palette bin(s)", self.oklab_bins.len()));
        }
        for e in &self.extensions {
            parts.push(format!(".{e}"));
        }
        if self.tags_any && self.exact_tags.is_empty() && self.tags.len() >= 2 {
            let names: Vec<String> = self.tags.iter().map(|t| format!("#{t}")).collect();
            parts.push(format!("any of {}", names.join(" ")));
        } else {
            for t in &self.tags {
                parts.push(format!("#{t}"));
            }
        }
        for t in &self.exact_tags {
            parts.push(format!("#{t} (exact)"));
        }
        for t in &self.excluded_tags {
            parts.push(format!("not #{t}"));
        }
        for t in &self.exact_excluded_tags {
            parts.push(format!("−#{t} (exact)"));
        }
        if self.tag_untagged && !self.untagged_only {
            parts.push("untagged".into());
        }
        if !self.search_query.trim().is_empty() {
            parts.push(format!("“{}”", self.search_query.trim()));
        }
        if self.untagged_only {
            parts.push("untagged".into());
        }
        if self.unsorted_only {
            parts.push("unsorted".into());
        }
        if parts.is_empty() {
            "All items".into()
        } else {
            parts.join(" · ")
        }
    }
}

#[derive(Debug, Clone)]
pub struct AssistantMessage {
    pub role: String,
    pub content: String,
    pub proposal: Option<ChangeSet>,
}

/// A destructive per-message Assistant action waiting for its second click (inline two-step
/// confirmation, like the mobile client).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantConfirm {
    /// Revert the conversation to this message and undo the change sets applied after it.
    Revert,
    /// Delete this message.
    Delete,
}

/// A deleted (or, as the only thread, cleared) Assistant thread that the toast's Undo restores.
#[derive(Debug, Clone)]
pub struct DeletedAssistantThread {
    /// Where the thread sat in the list.
    pub index: usize,
    pub thread: AssistantThread,
    /// `true` when it was the only thread and was cleared in place rather than removed.
    pub cleared: bool,
}

/// What the status toast's Undo pill undoes when the toast reports something other than a
/// desktop edit (those use the Ctrl+Z stack).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastUndo {
    /// The assistant change set with this id, when it is still the thread's last applied one.
    AssistantChange(ChangeSetId),
    /// The thread in [`DesktopState::assistant_deleted_thread`].
    DeletedThread,
}

/// Persisted conversation thread in the AI Assistant drawer (supports switching, renaming,
/// forking from any message, editing past messages, deleting, and reverting).
#[derive(Debug, Clone)]
pub struct AssistantThread {
    pub id: String,
    pub title: String,
    pub messages: Vec<AssistantMessage>,
    pub applied_history: Vec<ChangeSet>,
}

/// One stage of a background live query, stamped with the generation it was started for.
pub enum QueryDelivery {
    /// The fast first-paint batch (`complete` when it already holds every match).
    First {
        generation: u64,
        result: Result<LiveQueryPage, String>,
        complete: bool,
    },
    /// The full id snapshot (no LIMIT, no COUNT: the count is `ids.len()`).
    Snapshot {
        generation: u64,
        result: Result<Arc<QuerySnapshot>, String>,
    },
}

impl QueryDelivery {
    pub fn generation(&self) -> u64 {
        match self {
            Self::First { generation, .. } | Self::Snapshot { generation, .. } => *generation,
        }
    }
}

/// One recursive selection of active items feeds both strip counts. Latest is
/// a direct child, even when its newest image lives several levels deeper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeSummary {
    pub folder: FolderId,
    pub items: u32,
    pub unseen: u32,
    pub latest: Option<FolderId>,
}

impl ScopeSummary {
    fn from_catalog(cat: &crate::fast_catalog::FastCatalog, folder: FolderId) -> Self {
        let items = cat
            .by_folder_recursive
            .get(&folder)
            .map(|all| all & &cat.active)
            .unwrap_or_default();
        let children = cat
            .folder_children
            .get(&folder)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // Wide branches typically contain one of the newest items in the
        // catalogue. Check a bounded prefix before walking just this subtree.
        let recent = cat
            .by_created_desc
            .iter()
            .take(128)
            .find(|&&slot| items.contains(slot));
        let latest = recent
            .and_then(|&slot| {
                children.iter().copied().find(|id| {
                    cat.by_folder_recursive
                        .get(id)
                        .is_some_and(|set| set.contains(slot))
                        && cat.created_at_ms[slot as usize] > 0
                })
            })
            .or_else(|| {
                // A parent can hold direct items too. Those don't make any child newer.
                let mut best = None;
                let mut newest = 0;
                for id in children {
                    if let Some(set) = cat.by_folder_recursive.get(id) {
                        for slot in set.iter() {
                            let date = cat.created_at_ms[slot as usize];
                            if date > newest && items.contains(slot) {
                                newest = date;
                                best = Some(*id);
                            }
                        }
                    }
                }
                best
            });
        Self {
            folder,
            items: items.len() as u32,
            unseen: items.intersection_len(&cat.unseen) as u32,
            latest,
        }
    }
}

/// How often the tray asks the local Suzaku Server for its status.
pub const SERVER_STATUS_EVERY: std::time::Duration = std::time::Duration::from_secs(10);
/// Shorter retry right after launch while `spawn_daemon_if_needed` starts the server.
const SERVER_STATUS_STARTUP_RETRY: std::time::Duration = std::time::Duration::from_secs(2);
const SERVER_STATUS_STARTUP_ATTEMPTS: u8 = 5;

/// Outcome of off-thread Copy Image preparation, applied on the UI thread when polled.
pub enum CopyImageOutcome {
    MissingOriginal,
    Image(rune::ClipboardImage),
    PathFallback(PathBuf),
}

/// Completed off-thread Copy Image preparation waiting to be written to the OS clipboard.
pub struct CopyImageDelivery {
    pub generation: u64,
    pub library: Option<std::sync::Weak<LiveLibrary>>,
    pub outcome: CopyImageOutcome,
}

/// Result of a small off-thread library lookup, applied by [`DesktopState::drain_aux`].
pub enum AuxDelivery {
    Originals(Box<crate::dialogs::originals::Delivery>),
    OpenWithFailed(String),
    ViewerPath {
        generation: u64,
        pane: usize,
        id: ItemId,
        path: Option<PathBuf>,
    },
    Scope {
        key: (FolderId, i64),
        summary: Option<ScopeSummary>,
    },
    /// The folder tree and tag catalog, loaded off the UI thread for request `generation`
    /// from the direct counts in `snapshot` (see [`DesktopState::reload_library_metadata_async`]).
    FolderTree {
        generation: u64,
        tag_catalog_generation: u64,
        snapshot: HashMap<u32, u32>,
        result: Box<Result<crate::library::FolderTree, String>>,
    },
    /// Only the tag catalog, tag groups & parent links changed: re-read off the UI thread.
    TagCatalog {
        generation: u64,
        catalog: HashMap<TagId, TagDisplayInfo>,
        groups: Vec<TagGroup>,
        members: HashMap<TagGroupId, Vec<TagId>>,
        parents: HashMap<TagId, TagId>,
    },
    /// Recursive active item counts per tag (respecting locked folders), computed off-thread.
    TagRecursiveCounts {
        generation: u64,
        counts: HashMap<TagId, u32>,
    },
    /// Tag item counts and group colours for the Quick Switcher's Tags tab.
    TagStats(Arc<crate::quick_switcher::TagStats>),
    /// Cover thumbnails for `requested` folders (`covers` holds the ones that resolved).
    Covers {
        generation: u64,
        requested: Vec<FolderId>,
        covers: HashMap<FolderId, PathBuf>,
    },
    /// The authoritative detail of `id`, for the request stamped `generation`.
    Detail {
        generation: u64,
        id: ItemId,
        result: Box<Result<Option<(Item, InspectorExtraMeta)>, String>>,
    },
    /// Fresh sidebar counters (a COUNT over the whole library, off the UI thread).
    Counts {
        generation: u64,
        counts: crate::library::LibraryCounts,
    },
    /// Smart Folder counts computed for `key` (catalog stamp, presets rev, preset count,
    /// tag catalog size, lock epoch).
    /// `None`: the catalog was not fresh while they were computed (a rebuild landed stale during
    /// another process's burst of commits), so the previous counts stay and the poll tries again.
    SmartFolderCounts {
        key: (i64, u64, usize, usize, u64),
        counts: Option<HashMap<String, u32>>,
    },
    /// What Empty Trash would delete and leave, for the confirmation dialog.
    TrashPlan(Result<crate::library::EmptyTrashPlan, String>),
    /// An Empty Trash run finished on its worker.
    TrashEmptied(Result<crate::library::EmptyTrashReport, String>),
    /// Finished duplicate-finder scan (off the UI thread) for `mode`; `unhashed` counts the
    /// images Similar mode could not consider yet (always 0 in Identical mode).
    Duplicates {
        generation: u64,
        mode: DuplicateMode,
        groups: Vec<DuplicateGroup>,
        unhashed: u64,
    },
    /// Batch-inspector metadata (folders, shared note, shared URL) computed off the UI thread
    /// for `(key, generation)`.
    MultiMeta {
        key: u64,
        generation: u64,
        snapshot: crate::inspector::MultiMetaSnapshot,
    },
    /// Active moodboard item metadata hydrated off the UI thread on a dedicated read-only SQLite
    /// connection for `(board_id, meta_generation, request_id)`. `lookups: None` indicates a
    /// transient lookup error or worker unwind so `pending_hydration` is cleared without caching.
    BoardHydration {
        board_id: String,
        meta_generation: u64,
        request_id: u64,
        queried_refs: Vec<String>,
        lookups: Option<HashMap<String, crate::library::BoardItemLookup>>,
    },
    /// Background OCR re-index completed for `lib_db_path`.
    OcrReindexDone {
        lib_db_path: PathBuf,
        result: std::result::Result<usize, String>,
    },
    /// Background pHash backfill wrote new hashes; refresh Similar mode if it is open.
    PhashBackfillDone,
    /// Background camera-EXIF backfill indexed new EXIF metadata; refresh active EXIF view.
    ExifBackfillDone,
    /// The selected image needs a fresh extraction, even if the previous scan has ended.
    OcrQueued,
    /// Background or manual OCR finished for an item (or a backfill batch settled).
    OcrUpdated {
        manual: bool,
        refresh_search: bool,
        item_id: Option<ItemId>,
        text: Option<String>,
        error: Option<String>,
    },
    /// Local daemon mobile-pairing status probe / toggle result (off the UI thread).
    Pairing(crate::library::DaemonPairingInfo),
    /// The tray's periodic Suzaku Server status probe (see [`DesktopState::poll_server_status`]).
    ServerStatus {
        generation: u64,
        info: crate::library::DaemonPairingInfo,
    },
    /// Paired mobile devices list fetched from `GET /api/server/devices` (off the UI thread).
    PairedDevices {
        generation: u64,
        result: Result<Vec<crate::library::PairedDeviceInfo>, String>,
    },
    /// Paired mobile device revocation reply from `POST /api/server/devices/revoke`.
    PairedDeviceRevoked {
        id: String,
        name: String,
        result: Result<Vec<crate::library::PairedDeviceInfo>, String>,
    },
    /// Preloaded All Tags browser rows & group colours (off the UI thread).
    TagsBrowser {
        rev: u64,
        entries: Vec<(TagId, String, String, u32)>,
        colors: HashMap<String, String>,
    },
    /// Progress of an import or export, for the bottom banner.
    Progress {
        label: String,
        fraction: f32,
    },
    /// A finished import or export.
    Task(crate::ops::TaskDone),
    /// Files downloaded off-thread from pasted `http(s)` URLs, each with the URL it came from,
    /// ready to import (`failed` counts URLs that could not be fetched).
    PastedDownloads {
        downloads: Vec<(PathBuf, String)>,
        failed: usize,
    },
    FolderReordered {
        folder: FolderId,
        moved_count: usize,
        result: Result<Option<crate::library::FolderReorderDiff>, String>,
    },
}

/// What [`FolderIndex`] was built from. `revision` ([`DesktopState::folder_data_revision`])
/// covers in-place edits of `folders`; the rest cross-checks the cheap parts, so replacing the
/// vector or adding a folder invalidates the index even if a call site forgot to bump the
/// revision (the same contract as the sidebar's row cache).
#[derive(Clone, PartialEq, Eq)]
struct FolderIndexKey {
    revision: u64,
    folders_ptr: usize,
    folders_len: usize,
    first: Option<FolderId>,
    last: Option<FolderId>,
}

/// O(1) folder lookups for a 54,625-folder tree, rebuilt only when [`FolderIndexKey`] changes
/// (see [`DesktopState::touch_folder_tree`]) instead of scanning `folders` on every frame.
#[derive(Clone, Default)]
pub struct FolderIndex {
    key: Option<FolderIndexKey>,
    /// Folder id → position in `DesktopState::folders` (the first folder wins on a duplicate id).
    pub folder_by_id: HashMap<FolderId, usize>,
    /// Direct children per parent (`None` = top level) in `folders` order.
    pub children_by_parent: HashMap<Option<FolderId>, Vec<FolderId>>,
    /// The same children in manual order: `(sort_order, lowercase name, id)`.
    pub children_sorted: HashMap<Option<FolderId>, Vec<FolderId>>,
    /// The same children as a `[` / `]` stepping ring: `(sort_order, id)`.
    rings: HashMap<Option<FolderId>, Vec<FolderId>>,
    /// Position within the parent ring, indexed by the folder's slot in `folders`.
    ring_positions: Vec<usize>,
    /// The heading and footer must not enumerate a creator's sets on every frame.
    first_unseen: HashMap<FolderId, FolderId>,
    child_items: HashMap<FolderId, u32>,
    all_folder_items: u32,
    /// Pinned folder ids sorted by `(lowercase name, id)` once per tree edit (never per frame).
    pub pinned_sorted: Vec<FolderId>,
    /// Number of folders with `unseen_count > 0`, computed once per tree edit (never per frame).
    pub unseen_folder_count: u32,
    /// Folders that directly carry an Eagle password verifier.
    pub direct_protected: HashSet<FolderId>,
    /// Constant-time-comparable verifier fingerprints for every directly protected folder.
    pub verifier_fingerprints: HashMap<FolderId, phoenix_core::folder_lock::VerifierFingerprint>,
    /// For every folder that is itself password-protected or sits under one, the chain of
    /// password-protected `FolderId`s ordered outermost-to-innermost (empty when no folder in the
    /// library carries a password).
    pub protected_ancestors: HashMap<FolderId, Vec<FolderId>>,
}

impl FolderIndex {
    fn build(key: FolderIndexKey, folders: &[Folder]) -> Self {
        let mut folder_by_id = HashMap::with_capacity(folders.len());
        let mut children_by_parent: HashMap<Option<FolderId>, Vec<usize>> = HashMap::new();
        let mut pinned_indices: Vec<usize> = Vec::new();
        let mut unseen_folder_count: u32 = 0;
        let mut direct_protected: HashSet<FolderId> = HashSet::new();
        let mut verifier_fingerprints: HashMap<
            FolderId,
            phoenix_core::folder_lock::VerifierFingerprint,
        > = HashMap::new();
        for (index, folder) in folders.iter().enumerate() {
            let is_primary = match folder_by_id.entry(folder.id) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(index);
                    true
                }
                std::collections::hash_map::Entry::Occupied(_) => false,
            };
            children_by_parent
                .entry(folder.parent_id)
                .or_default()
                .push(index);
            if folder.pinned {
                pinned_indices.push(index);
            }
            if folder.unseen_count > 0 {
                unseen_folder_count = unseen_folder_count.saturating_add(1);
            }
            if is_primary && let Some(verifier) = folder.password_verifier() {
                direct_protected.insert(folder.id);
                verifier_fingerprints.insert(
                    folder.id,
                    phoenix_core::folder_lock::VerifierFingerprint::from_verifier(&verifier),
                );
            }
        }
        pinned_indices.sort_by_cached_key(|&i| (folders[i].name.to_lowercase(), folders[i].id.0));
        let pinned_sorted = pinned_indices.iter().map(|&i| folders[i].id).collect();
        let mut children_sorted = HashMap::with_capacity(children_by_parent.len());
        let mut rings = HashMap::with_capacity(children_by_parent.len());
        let mut ring_positions = vec![0; folders.len()];
        let mut first_unseen = HashMap::new();
        let mut child_items = HashMap::new();
        let mut all_folder_items = 0u32;
        for (parent, kids) in &children_by_parent {
            let mut by_name = kids.clone();
            by_name.sort_by_cached_key(|&i| {
                let f = &folders[i];
                (f.sort_order, f.name.to_lowercase(), f.id.0)
            });
            children_sorted.insert(*parent, by_name.iter().map(|&i| folders[i].id).collect());
            let mut by_id = kids.clone();
            by_id.sort_unstable_by_key(|&i| (folders[i].sort_order, folders[i].id.0));
            let mut total = 0u32;
            for (position, &slot) in by_id.iter().enumerate() {
                ring_positions[slot] = position;
                let folder = &folders[slot];
                total = total.saturating_add(folder.item_count);
                if let Some(parent) = parent
                    && folder.unseen_count > 0
                {
                    first_unseen.entry(*parent).or_insert(folder.id);
                }
            }
            all_folder_items = all_folder_items.saturating_add(total);
            if let Some(parent) = parent {
                child_items.insert(*parent, total);
            }
            rings.insert(*parent, by_id.iter().map(|&i| folders[i].id).collect());
        }
        let protected_ancestors = if direct_protected.is_empty() {
            HashMap::new()
        } else {
            let parents: HashMap<FolderId, Option<FolderId>> = folder_by_id
                .iter()
                .map(|(&fid, &slot)| {
                    let parent = folders[slot]
                        .parent_id
                        .filter(|pid| folder_by_id.contains_key(pid));
                    (fid, parent)
                })
                .collect();
            phoenix_core::folder_lock::build_protected_chains(&parents, &direct_protected)
        };
        Self {
            key: Some(key),
            folder_by_id,
            children_by_parent: children_by_parent
                .into_iter()
                .map(|(parent, kids)| (parent, kids.iter().map(|&i| folders[i].id).collect()))
                .collect(),
            children_sorted,
            rings,
            ring_positions,
            first_unseen,
            child_items,
            all_folder_items,
            pinned_sorted,
            unseen_folder_count,
            direct_protected,
            verifier_fingerprints,
            protected_ancestors,
        }
    }
}

/// How long a toast stays: trivial echoes of a state toggle (loupe on/off, a slideshow or seek
/// echo) ~1 s, ordinary confirmations ~2 s (a little longer for a long message), and a toast that
/// reports an undoable edit long enough to use its Undo button. The one place that decides it.
pub const TOAST_TRIVIAL_S: f64 = 1.0;
pub const TOAST_NORMAL_S: f64 = 2.0;
pub const TOAST_UNDO_S: f64 = 6.0;
pub const TOAST_ERROR_S: f64 = 4.0;

pub fn toast_duration_s(message: &str, undoable: bool) -> f64 {
    if undoable {
        return TOAST_UNDO_S;
    }
    if toast_is_trivial(message) {
        return TOAST_TRIVIAL_S;
    }
    // A failure says what went wrong: leave it up longer than a confirmation.
    if message.starts_with("Could not")
        || message.starts_with("Couldn't")
        || message.contains(" failed")
        || message.contains("failed:")
    {
        return TOAST_ERROR_S;
    }
    // Reading time for long messages (errors name what failed): +1 s per ~25 characters past 50.
    let extra = message.chars().count().saturating_sub(50) as f64 / 25.0;
    (TOAST_NORMAL_S + extra).min(5.0)
}

/// A toast that only echoes a toggle the user just made and can see: nobody needs to read it.
fn toast_is_trivial(message: &str) -> bool {
    const PREFIXES: [&str; 14] = [
        "Loupe ",
        "Slideshow ",
        "Video muted",
        "Video unmuted",
        "Speed ",
        "Volume ",
        "Step ",
        "Cleared A–B",
        "Set A at",
        "Window ",
        "Enabled",
        "Disabled",
        "Viewer detached",
        "Include subfolder items",
    ];
    if PREFIXES.iter().any(|p| message.starts_with(p)) {
        return !message.starts_with("Loupe works");
    }
    // A seek echo: "+10s · 0:20 / 2:00".
    message
        .chars()
        .next()
        .is_some_and(|c| c == '+' || c == '-' || c == '−')
        && message.contains('s')
        && message.contains('/')
}

/// How long the header's column-count badge lingers after the last slider change.
pub const ZOOM_BADGE_HOLD_S: f64 = 1.2;

/// A one-shot result slot filled by a background thread and drained on the UI thread's poll.
pub type JobSlot<T> = Arc<Mutex<Option<T>>>;

/// What one sync from an adopted Eagle library changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EagleSyncSummary {
    pub added: usize,
    pub updated: usize,
    pub folders_synced: usize,
    pub skipped: usize,
    /// Items moved to the trash because Eagle deleted them.
    pub trashed: usize,
    /// The folder tree (or the tag groups) changed: the tree is read again.
    pub structure_changed: bool,
    /// Only new tags appeared: the tag catalog is read again, the folder tree is not.
    pub tags_changed: bool,
    /// Smart Folder presets added or updated from Eagle smart folders: the list is reloaded.
    pub smart_folders: usize,
    /// Eagle smart-folder rules that import could not translate (shown in the toast).
    pub smart_folder_issues: usize,
    /// Fresh direct item counts of the folders that changed; `None` means too many changed and
    /// the whole tree is reloaded instead.
    pub folder_counts: Option<Vec<(FolderId, u32)>>,
    /// Set on the delivery that ends a burst of live-watcher syncs: the burst's total, for one
    /// summary toast (earlier deliveries of the burst apply quietly).
    pub announce: Option<Box<EagleSyncSummary>>,
}

impl EagleSyncSummary {
    /// Whether the sync changed anything the grid shows.
    pub fn changed(&self) -> bool {
        self.added > 0
            || self.updated > 0
            || self.folders_synced > 0
            || self.trashed > 0
            || self.structure_changed
            || self.tags_changed
            || self.smart_folders > 0
            || self.smart_folder_issues > 0
    }

    fn from_report(report: crate::library::eagle_sync::EagleSyncReport) -> Self {
        Self {
            added: report.added,
            updated: report.updated,
            folders_synced: report.folders_synced,
            skipped: report.skipped,
            trashed: report.trashed,
            structure_changed: report.folders_synced > 0,
            tags_changed: report.new_tags > 0,
            smart_folders: report.smart_folders,
            smart_folder_issues: report.smart_folder_issues,
            folder_counts: None,
            announce: None,
        }
    }
}

/// Runs one sync of `lib` from its Eagle library on a worker thread; the flag is set when the
/// sync should stop (Read-Only Mode turned on, library switched).
pub type EagleSyncRunner = fn(&LiveLibrary, &AtomicBool) -> Result<EagleSyncSummary, String>;

/// Cancels and joins an active `suzaku-eagle-sync` worker when `DesktopState` is dropped so its
/// cloned `Arc<LiveLibrary>` releases `DatabaseLease` (`open.lock`) before any portable snapshot
/// restore or storage move runs. Interactive UI cancels and library switches detach via
/// [`Self::cancel_and_detach`] so the UI thread never blocks.
pub struct EagleSyncHandle {
    cancel: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl EagleSyncHandle {
    pub fn cancel_and_detach(&self) {
        self.cancel.store(true, Ordering::Release);
        if let Ok(mut guard) = self.thread.lock() {
            drop(guard.take());
        }
    }

    pub fn detach_finished(&self) {
        if let Ok(mut guard) = self.thread.lock() {
            drop(guard.take());
        }
    }
}

impl Drop for EagleSyncHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

fn finish_eagle_sync_report(
    lib: &LiveLibrary,
    report: crate::library::eagle_sync::EagleSyncReport,
) -> EagleSyncSummary {
    let mut summary = EagleSyncSummary::from_report(report);
    if report.cancelled {
        return summary;
    }
    if report.has_changes() {
        // Worker thread: one indexed count per changed folder, never on the UI thread.
        summary.folder_counts = lib.take_eagle_folder_counts();
    }
    summary
}

/// Runs one forced full sync pass against the open adopted Eagle library (explicit user click).
fn run_eagle_sync(lib: &LiveLibrary, cancel: &AtomicBool) -> Result<EagleSyncSummary, String> {
    let report = lib.sync_from_eagle_cancellable(cancel)?;
    Ok(finish_eagle_sync_report(lib, report))
}

/// Runs one incremental launch auto-sync pass against the open adopted Eagle library.
fn run_eagle_launch_sync(
    lib: &LiveLibrary,
    cancel: &AtomicBool,
) -> Result<EagleSyncSummary, String> {
    let report = lib.sync_from_eagle_launch_cancellable(cancel)?;
    Ok(finish_eagle_sync_report(lib, report))
}

fn format_eagle_sync_toast(summary: &EagleSyncSummary) -> String {
    let mut text = format!(
        "Synced: {} added · {} updated",
        summary.added, summary.updated
    );
    if summary.folders_synced > 0 {
        text.push_str(&format!(
            " · {} folder{}",
            summary.folders_synced,
            if summary.folders_synced == 1 { "" } else { "s" }
        ));
    }
    if summary.trashed > 0 {
        text.push_str(&format!(" · {} removed at the source", summary.trashed));
    }
    if summary.smart_folders > 0 {
        text.push_str(&format!(
            " · {} Smart Folder{}",
            summary.smart_folders,
            if summary.smart_folders == 1 { "" } else { "s" }
        ));
    }
    if summary.smart_folder_issues > 0 {
        // Also when no preset changed: an Eagle folder that cannot be imported at all.
        text.push_str(&format!(
            " · {} Eagle Smart Folder rule{} not carried over (see the Smart Folders tooltips)",
            summary.smart_folder_issues,
            if summary.smart_folder_issues == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    text
}

/// Bumped on every library switch so background results computed against the previous
/// library (auto-tag scans, WASM/script plugin hooks) are dropped instead of being applied to
/// the new one.
static LIBRARY_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Returns the current monotonic library generation counter.
pub fn current_library_generation() -> u64 {
    LIBRARY_GENERATION.load(Ordering::SeqCst)
}

/// The cancel check of a background job started for the library generation `generation`: true
/// once another library has been switched in (see [`current_library_generation`]).
pub(crate) fn library_cancel(generation: u64) -> impl Fn() -> bool + Send + Sync + 'static {
    move || current_library_generation() != generation
}

/// What the prewarm worker has done, shared with the UI thread (which only ever `try_lock`s it).
#[derive(Default)]
pub(crate) struct PrewarmShared {
    /// Folders whose first screens are warm, picked ahead for `Random Folder`. Only a folder
    /// whose warm-up ran against a fresh catalog gets in.
    pub pool: Vec<FolderId>,
    /// The catalog stamp and time the sidebar views were last warmed completely.
    pub views: Option<(i64, std::time::Instant)>,
    /// The catalog stamp at which fewer eligible folders existed than the pool wants, so the
    /// refill is not retried until the stamp moves.
    pub exhausted: Option<i64>,
    /// A job is queued or running.
    pub running: bool,
    pub last_submit: Option<std::time::Instant>,
    /// Jobs in a row that found the catalog stale (or could not warm the views): the pace of
    /// the next one slows down with it, so a long burst of daemon commits does not wake the UI
    /// once a second. A job against a fresh catalog resets it.
    pub failures: u32,
}

/// What [`PrewarmShared::plan`] decided.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrewarmPlan {
    Idle,
    /// Nothing yet: ask again in this long.
    Wait(std::time::Duration),
    Run {
        views: bool,
        want: usize,
    },
}

impl PrewarmShared {
    /// How many folders `Random Folder` keeps warm ahead of the click.
    pub(crate) const RANDOM_POOL: usize = 6;
    /// The least time between two prewarms of the sidebar views: the catalog stamp moves with
    /// every edit, the views do not need warming for each one.
    pub(crate) const VIEWS_EVERY: std::time::Duration = std::time::Duration::from_secs(20);
    /// The least time between two jobs, and the poll interval while the catalog is not loaded:
    /// a job that found the catalog stale is retried at this pace until it is fresh.
    pub(crate) const RETRY: std::time::Duration = std::time::Duration::from_secs(1);
    /// The longest the pace backs off to.
    pub(crate) const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);

    /// The least time between two jobs: [`Self::RETRY`] doubled per failure in a row, capped at
    /// [`Self::MAX_BACKOFF`] (1, 2, 4, 8, 16, 30 s ...).
    pub(crate) fn pace(&self) -> std::time::Duration {
        (Self::RETRY * 2u32.saturating_pow(self.failures.min(8))).min(Self::MAX_BACKOFF)
    }

    /// What to do for a catalog with this `stamp` (the UI's cheap, non-blocking decision).
    pub(crate) fn plan(&self, stamp: i64, now: std::time::Instant) -> PrewarmPlan {
        if self.running {
            // The worker wakes the UI when it ends.
            return PrewarmPlan::Idle;
        }
        let views = self.views.is_none_or(|(at, when)| {
            at != stamp && now.saturating_duration_since(when) >= Self::VIEWS_EVERY
        });
        let want = if self.exhausted == Some(stamp) {
            0
        } else {
            Self::RANDOM_POOL.saturating_sub(self.pool.len())
        };
        if !views && want == 0 {
            return PrewarmPlan::Idle;
        }
        if let Some(last) = self.last_submit {
            let wait = self
                .pace()
                .saturating_sub(now.saturating_duration_since(last));
            if !wait.is_zero() {
                return PrewarmPlan::Wait(wait);
            }
        }
        PrewarmPlan::Run { views, want }
    }
}

/// Clears [`PrewarmShared::running`] when the job ends, however it ends.
struct PrewarmRunning(Arc<Mutex<PrewarmShared>>);

impl Drop for PrewarmRunning {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).running = false;
    }
}

/// What a prewarm job needs from the UI state, captured when it is submitted.
pub(crate) struct PrewarmJob {
    pub views: bool,
    pub want: usize,
    pub stamp: i64,
    pub exclude: Option<FolderId>,
    pub base_sort: (SortKey, SortDir),
    /// Folders that remember their own sort.
    pub overrides: HashMap<FolderId, SortOrder>,
    pub include_subfolders: bool,
}

impl PrewarmJob {
    /// The query a click on `folder` would run: its own saved sort, else the base sort.
    fn folder_query(&self, folder: FolderId) -> LiveQuery {
        let (sort_key, sort_dir) = self
            .overrides
            .get(&folder)
            .map_or(self.base_sort, |o| (o.key, o.dir));
        LiveQuery {
            folder: Some(folder),
            include_subfolders: self.include_subfolders,
            sort_key,
            sort_dir,
            ..LiveQuery::default()
        }
    }
}

/// The prewarm job body (off the UI thread). Never reads a stale catalog and records progress
/// only for work that ran against a fresh one: a stale or cancelled run leaves `shared` as it
/// was, so the next poll retries.
pub(crate) fn run_prewarm(
    lib: &LiveLibrary,
    shared: &Mutex<PrewarmShared>,
    job: &PrewarmJob,
    cancelled: &(dyn Fn() -> bool + Sync),
) {
    use crate::library::Prewarm;
    let lock = || shared.lock().unwrap_or_else(|e| e.into_inner());
    // A stale catalog backs the pace off; a fresh one resets it.
    let fail = || {
        let mut shared = lock();
        shared.failures = shared.failures.saturating_add(1);
    };
    if cancelled() {
        return;
    }
    if !lib.catalog_is_fresh() {
        fail();
        return;
    }
    lock().failures = 0;
    if job.views {
        let queries: Vec<LiveQuery> = crate::fast_catalog::DEFAULT_SMART_VIEW_KEYS
            .iter()
            .map(|&key| crate::fast_catalog::FastCatalog::smart_view_query(key))
            .collect();
        match lib.prewarm_queries(&queries, cancelled) {
            Prewarm::Done => lock().views = Some((job.stamp, std::time::Instant::now())),
            Prewarm::Cancelled => return,
            Prewarm::Stale | Prewarm::Skipped => {
                fail();
                return;
            }
        }
    }
    if job.want == 0 {
        return;
    }
    let Some(mut candidates) = lib.random_folder_candidates() else {
        fail();
        return;
    };
    let have = lock().pool.clone();
    candidates.retain(|id| Some(*id) != job.exclude && !have.contains(id));
    for id in crate::sidebar::pick_distinct(candidates, job.want, crate::sidebar::clock_seed()) {
        match lib.prewarm_queries(&[job.folder_query(id)], cancelled) {
            Prewarm::Done => lock().pool.push(id),
            // Not warm (manual folder order, unreadable rows): left out, never counted as warm.
            Prewarm::Skipped => {}
            Prewarm::Cancelled => return,
            Prewarm::Stale => {
                fail();
                return;
            }
        }
    }
    // The pool could not be filled (too few eligible folders, or the rest are not warmable):
    // no point retrying at this catalog stamp.
    let mut shared = lock();
    if shared.pool.len() < PrewarmShared::RANDOM_POOL {
        shared.exhausted = Some(job.stamp);
    }
}

/// One Duplicate Finder scan in `mode` excluding `locked_folders`: the groups, and (Similar mode)
/// how many unlocked images had no perceptual hash yet, so the screen can say the result is still
/// incomplete.
fn scan_duplicates(
    lib: &LiveLibrary,
    mode: DuplicateMode,
    locked_folders: &[FolderId],
) -> (Vec<DuplicateGroup>, u64) {
    const GROUP_LIMIT: usize = 200;
    match mode {
        DuplicateMode::Identical => (
            lib.find_duplicate_groups_excluding(GROUP_LIMIT, locked_folders),
            0,
        ),
        DuplicateMode::Similar(sensitivity) => (
            lib.find_similar_groups_excluding(
                sensitivity.max_distance(),
                GROUP_LIMIT,
                locked_folders,
            ),
            lib.count_unhashed_images_excluding(locked_folders),
        ),
    }
}

/// The user-facing name of a library: never the pre-rebrand `Phoenix` default or an empty
/// string, which both read as the `Suzaku` wordmark.
pub fn display_library_name(name: &str) -> &str {
    let name = name.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("phoenix") {
        "Suzaku"
    } else {
        name
    }
}

/// One section of the All Tags browser. Persisted groups are keyed by id, so ungrouped tags (shown
/// as `General`) never mix with a group the user named "General".
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TagSection {
    Group(TagGroupId),
    /// Tags outside every persisted group, under their display name.
    Ungrouped(String),
}

/// Cached All Tags browser payload `(rev, entries, group_colors)` loaded off the UI thread.
pub type TagsBrowserCache = (
    u64,
    Vec<(TagId, String, String, u32)>,
    HashMap<String, String>,
);

/// The built-in demo has no database from which Undo can reload a removed card.
#[derive(Clone)]
pub(crate) struct DemoTrashRow {
    position: usize,
    item: ItemSummary,
    media: Option<(PathBuf, u8)>,
}

#[derive(Clone)]
pub struct DesktopState {
    pub dark: bool,
    pub active_view: ActiveView,
    pub active_folder: Option<FolderId>,
    pub folders: Vec<Folder>,
    pub sidebar_expanded: HashSet<FolderId>,
    pub sidebar_jump: String,
    /// Bumped whenever the folder tree's rows can change in place (a folder is created or
    /// pinned, a branch is expanded or collapsed). The sidebar caches the flattened rows
    /// against it plus the filter text and the expanded set; see
    /// [`DesktopState::touch_folder_tree`].
    pub folder_tree_revision: u64,
    /// Bumped only when `folders` itself is edited in place (create, pin, rename, counts), not
    /// by expanding or collapsing a branch: the folder index depends on the data alone, so a `]`
    /// step (which expands the folder it opens) never rebuilds a 54 k-folder index.
    pub folder_data_revision: u64,
    /// Cached folder lookups; rebuilt lazily when the folder tree changes. Read it through
    /// [`DesktopState::folder`], [`DesktopState::child_folders`],
    /// [`DesktopState::child_folder_ids`] and [`DesktopState::sibling_ring`].
    pub folder_index: RefCell<FolderIndex>,
    /// The [`assets::decode_epoch`] the UI last painted; see [`DesktopState::poll_decode_epoch`].
    pub last_decode_epoch: u64,
    pub last_grayscale_epoch: u64,
    pub last_detached_grayscale_epoch: u64,
    pub last_font_preview_epoch: u64,
    pub last_detached_font_preview_epoch: u64,
    pub last_model3d_preview_epoch: u64,
    pub last_detached_model3d_preview_epoch: u64,
    pub last_bookmark_preview_epoch: u64,
    pub last_detached_bookmark_preview_epoch: u64,
    pub last_funscript_preview_epoch: u64,
    pub last_detached_funscript_preview_epoch: u64,
    /// Finished off-thread lookups (folder covers, selection detail) waiting for the UI thread.
    pub aux_inbox: Arc<Mutex<Vec<AuxDelivery>>>,
    /// The URL each downloaded pasted file came from, keyed by its temp path, until the import
    /// that takes the file stores it as the new item's source URL (see
    /// [`DesktopState::store_pasted_sources`]).
    pub pasted_sources: std::collections::HashMap<PathBuf, String>,
    /// Bounded single-thread coalescing workers (replace unbounded `std::thread::spawn` storms).
    pub query_worker: Arc<CoalescingWorker>,
    pub detail_worker: Arc<CoalescingWorker>,
    /// Each comparison pane can replace its own pending lookup on rapid navigation.
    pub viewer_path_workers: [Arc<CoalescingWorker>; 2],
    pub viewer_path_requests: [Cell<Option<(ItemId, std::time::Instant)>>; 2],
    /// Offloads Copy Image path resolution, validation, decoding, and PNG encoding off the UI thread.
    pub copy_image_worker: Arc<CoalescingWorker>,
    /// Monotonic id of the newest Copy Image request; older completions are dropped.
    pub copy_image_generation: u64,
    /// Latest completed Copy Image result waiting for `on_poll` / `detached_viewer_poll`.
    pub copy_image_inbox: Arc<Mutex<Option<CopyImageDelivery>>>,
    pub counts_worker: Arc<CoalescingWorker>,
    /// Dedicated coalescing worker for recursive tag counts so ordinary sidebar counters never
    /// cancel or queue behind cold recursive tag counts.
    pub tag_counts_worker: Arc<CoalescingWorker>,
    /// Folder-tree reloads (54k folders) and tag-catalog reloads after a sync.
    pub tree_worker: Arc<CoalescingWorker>,
    pub tag_catalog_worker: Arc<CoalescingWorker>,
    /// Generation of the newest folder-tree request; older results are dropped.
    pub tree_generation: u64,
    /// Generation of the newest tag-catalog reload; older results are dropped.
    pub tag_catalog_generation: u64,
    /// Generation of the newest sidebar counts request; older results are dropped.
    pub counts_generation: u64,
    /// Generation of the newest duplicate scan; bumped on rescan, mode switch, and relock.
    pub duplicates_generation: u64,
    /// Monotonic epoch bumped on every folder lock/unlock, app lock, or password change.
    pub lock_epoch: u64,
    /// Monotonic revision bumped whenever `smart_folders` is loaded or saved.
    pub smart_folders_rev: u64,
    /// Direct counts the sync computed since the newest tree request, re-applied over the tree
    /// when it arrives (it was read from older counts, and may not know a new folder yet).
    pub tree_pending_counts: HashMap<FolderId, u32>,
    pub duplicates_worker: Arc<CoalescingWorker>,
    /// Dedicated coalescing worker for off-thread moodboard item hydration.
    pub board_worker: Arc<CoalescingWorker>,
    /// Shared atomic mirror of `board.meta_generation` so `board_worker` cancels promptly on
    /// lock, folder-lock, item mutation, or library switch.
    pub board_meta_generation: Arc<AtomicU64>,
    /// Monotonic id of the newest active moodboard hydration request; older completions drop.
    pub board_hydration_req: Arc<AtomicU64>,
    pub originals_worker: Arc<CoalescingWorker>,
    /// Raised on library switch so an in-flight batch file/image export stops promptly.
    pub export_cancel: Arc<AtomicBool>,
    pub tags_worker: Arc<CoalescingWorker>,
    /// Counts the tags of a multi-selection for the inspector off the UI thread, and the
    /// inbox it leaves `(selection key, generation, tags)` in (see
    /// `inspector::multi_selection_tags`).
    pub multi_tags_worker: Arc<CoalescingWorker>,
    pub multi_tags_inbox: Arc<Mutex<Option<crate::inspector::MultiTagDelivery>>>,
    /// Computes batch-inspector folders, notes and URLs off the UI thread for the active
    /// multi-selection (delivered via [`AuxDelivery::MultiMeta`]).
    pub multi_meta_worker: Arc<CoalescingWorker>,
    /// Monotonic counter bumped on metadata edits, undo/redo, lock changes and library switches
    /// so stale in-flight [`AuxDelivery::MultiMeta`] answers are dropped.
    pub multi_meta_generation: Arc<AtomicU64>,
    /// Per-instance cached `(selection key, generation, snapshot)` for the batch inspector.
    pub multi_meta_cache: RefCell<Option<(u64, u64, crate::inspector::MultiMetaSnapshot)>>,
    /// `(selection key, generation)` currently queued on `multi_meta_worker`.
    pub multi_meta_pending: Cell<Option<(u64, u64)>>,
    /// Warms the first screens of the sidebar views and the Random Folder pool (see
    /// [`Self::poll_prewarm`]).
    pub prewarm_worker: Arc<CoalescingWorker>,
    /// What the prewarm worker has warmed so far (shared with it).
    pub(crate) prewarm: Arc<Mutex<PrewarmShared>>,
    pub covers_worker: Arc<CoalescingWorker>,
    pub reorder_worker: Arc<SerialWorker>,
    /// Monotonic id of the newest folder-cover wave; older in-flight waves stop cleanly.
    pub covers_generation: Arc<AtomicU64>,
    /// Monotonic id of the newest selection-detail request; older answers are discarded.
    pub detail_generation: Arc<AtomicU64>,
    /// Monotonic id bumped on relock / library switch so stale `ViewerPath` deliveries drop.
    pub viewer_path_generation: Arc<AtomicU64>,
    /// Cached All Tags browser payload `(rev, entries, group_colors)` loaded off the UI thread.
    pub tags_browser_rev: u64,
    pub tags_browser_cache: Option<TagsBrowserCache>,
    pub tags_browser_loading: bool,
    pub duplicates_loading: bool,
    /// How the Duplicate Finder groups files (Identical / Similar at a sensitivity).
    pub duplicates_mode: DuplicateMode,
    /// Images the last Similar scan could not consider (no perceptual hash yet).
    pub duplicates_unhashed: u64,
    /// Folders whose cover lookup is in flight (UI thread only), so one is never asked twice.
    pub covers_pending: HashSet<FolderId>,
    /// Folders confirmed to have no resolvable cover (cleared on structural folder edits).
    pub covers_empty: HashSet<FolderId>,
    /// The matching items: an id snapshot plus chunked, LRU-bounded hydrated rows.
    pub store: ItemStore,
    pub(crate) demo_trash: HashMap<ItemId, DemoTrashRow>,
    pub selected_item: Option<ItemId>,
    pub selected_item_detail: Option<Item>,
    pub multi_selection: HashSet<ItemId>,
    pub filter: Filter,
    pub sort_key: SortKey,
    pub sort_dir: SortDir,
    pub grid_columns: u32,
    /// `true` once the user explicitly adjusted the zoom slider (distinguishing an intentional
    /// pick of the default column count from the unadjusted pane-dependent fallback).
    pub grid_columns_manual: bool,
    /// Responsive cover count measured before building the zoom controls.
    pub cover_columns: Cell<Option<u32>>,
    /// Actual `(min, max)` items per visible row rendered by the Justified layout, so the zoom
    /// badge and status bar report the true visible column count instead of the abstract slider step.
    pub justified_visible_cols: Cell<Option<(u32, u32)>>,
    /// Measured unpadded height of the sidebar's top navigation section and its scroll viewport,
    /// so the bottom fade and end padding only appear when the top section actually overflows.
    pub sidebar_top_content_h: Cell<f32>,
    pub sidebar_top_viewport_h: Cell<f32>,
    pub scope_worker: Arc<CoalescingWorker>,
    pub scope_summary: Option<ScopeSummary>,
    pub scope_request: Option<(FolderId, i64)>,
    pub scope_retry: Option<std::time::Instant>,
    pub viewport: GridViewport,
    pub filter_popover_open: bool,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    /// The command palette's bound text editor. Runtime edits (typing, paste, cut,
    /// select-all, Backspace) mutate this model; [`DesktopState::set_command_palette_query`]
    /// keeps it in step with `command_palette_query` and `El::on_input_change` mirrors the
    /// other way, so the query never drifts from what the field shows.
    pub command_palette_edit: TextEdit,
    /// The Quick Switcher overlay (`Ctrl+J`): folders, tags and Smart Folders.
    pub quick_switcher: crate::quick_switcher::QuickSwitcher,
    pub inspector_open: bool,
    pub viewer_open: bool,
    /// True when the viewer was opened via pointer (double-click / expand button) so Rune's
    /// shared-element flight animates tile → viewer; keyboard opens stay 0 ms instant.
    pub viewer_opened_by_pointer: bool,
    /// A click on the viewer image waiting to tell a single click (toggle the chrome) from the
    /// first half of a double click (zoom).
    pub viewer_tap: crate::tap_debounce::TapDebounce,
    /// When the pointer last pressed a folder card or row (see `grid::folder_press_opens`).
    pub folder_pointer_press_s: f64,
    /// The suggestion popup of the focused tag field (Inspector, batch tagging).
    pub tag_popup: crate::tag_suggest::TagFieldPopup,
    /// A random photo picked by "Random Image" that waits for the snapshot holding it to land
    /// before the viewer opens on it (the library may have to switch to All first).
    pub pending_random_image: Option<(ItemId, std::time::Instant)>,
    pub viewer_zoom: f32,
    pub viewer_pan: (f32, f32),
    /// Custom preview text for the interactive font specimen viewer (`viewer.rs`).
    pub viewer_font_sample_edit: TextEdit,
    /// Interactive 3D turntable camera azimuth angle in degrees (`viewer.rs`).
    pub viewer_model3d_azimuth: f32,
    /// Interactive 3D turntable camera elevation angle in degrees (`viewer.rs`).
    pub viewer_model3d_elevation: f32,
    /// Whether the interactive 3D preview renders wireframe edges over a dark silhouette.
    pub viewer_model3d_wireframe: bool,
    pub assistant_open: bool,
    pub assistant_input: String,
    /// The assistant composer's text model. `El::on_input_change` mirrors it into
    /// `assistant_input`; app code that stages a prompt goes through
    /// [`DesktopState::set_assistant_input`] so both stay in step.
    pub assistant_edit: TextEdit,
    pub assistant_messages: Vec<AssistantMessage>,
    pub applied_history: Vec<ChangeSet>,
    pub search_query: String,
    pub total_items: u32,
    pub status_toast: Option<String>,
    /// Optional filter linked to the active `status_toast` so dismissing either the toast or the
    /// filter pill clears both cleanly.
    pub status_toast_filter: Option<ToastFilterLink>,
    /// Last-seen toast text + poll clock timestamp (seconds) for auto-dismissing transient toasts.
    pub status_toast_seen: Option<String>,
    pub status_toast_at_s: Option<f64>,
    /// Whether the toast on screen reports a recorded edit (an Undo step was recorded since the
    /// poll before it appeared). `None` until the poll has seen the toast.
    pub status_toast_undoable: Option<bool>,
    /// [`crate::undo::UndoStack::recorded_count`] at the last toast poll.
    pub status_toast_recorded: u64,
    /// The toast text and what its Undo pill undoes, for a toast that reports an assistant
    /// change set or a deleted thread. Only honoured while that exact text is on screen.
    pub toast_undo: Option<(String, ToastUndo)>,
    /// Bumped by every [`DesktopState::toast_with_undo`], so such a toast counts as a fresh edit.
    pub toast_undo_marks: u64,
    /// The toast text and file path offered by a one-click Reveal pill (e.g. after a moodboard
    /// export completes). Only honoured while that exact text is on screen.
    pub toast_reveal_path: Option<(String, PathBuf)>,
    /// Whether the sidebar footer's library-switcher popover is open.
    pub library_switcher_open: bool,
    /// True while dragging the header column-count slider, plus optional clock expiry so `−`/`+`
    /// clicks also briefly pop up the live column-count badge.
    pub zoom_slider_dragging: bool,
    pub zoom_badge_until_s: Option<f64>,
    /// Custom repo or `plugin.json` URL typed in Settings → Plugins installer.
    pub plugin_install_url: String,
    pub plugin_install_edit: TextEdit,
    /// Text fields of the funscript plugin's settings card.
    pub funscript_ui: crate::funscript::ui::FunscriptUi,
    /// Off-thread library job (Eagle adoption via the sibling `phoenix-cli`): the database path
    /// to switch to once it lands, drained by [`DesktopState::drain_library_job`].
    pub library_job: Option<JobSlot<Result<PathBuf, String>>>,
    /// A user-requested portable copy. Completing it never switches libraries.
    pub snapshot_job: Option<JobSlot<Result<PathBuf, String>>>,
    /// Settings → Library → Backup runtime state (off-thread listing, manual backup, restore confirm).
    pub backup: crate::backup_ui::BackupRuntime,
    /// Off-thread plugin install from a URL / repo: installed plugin names or an error, drained
    /// by `plugins::drain_plugin_install`.
    pub plugin_install_job: Option<JobSlot<crate::plugins::PluginInstallJobResult>>,
    /// Multi-source Plugin Store & repository sources state (Settings → Plugins).
    pub plugin_store_ui: crate::plugin_store_ui::PluginStoreUiState,
    pub plugin_folder_job: Option<Arc<std::sync::OnceLock<Option<PathBuf>>>>,
    pub plugin_starting: bool,
    pub plugin_scan: Option<crate::plugins::PluginScan>,
    /// Off-thread sync of an adopted Eagle library, drained by
    /// [`DesktopState::drain_eagle_sync_job`].
    pub eagle_sync_job: Option<JobSlot<Result<EagleSyncSummary, String>>>,
    /// The running `eagle_sync_job` was started automatically (launch auto-sync): it reports
    /// only real changes and stays quiet on errors.
    pub eagle_sync_auto: bool,
    /// Cancel token of the running `eagle_sync_job` (set when Read-Only Mode turns on or the
    /// library is switched, so the worker stops writing).
    pub eagle_sync_cancel: Arc<AtomicBool>,
    /// Lifecycle guard that cancels and joins `suzaku-eagle-sync` when `DesktopState` drops.
    pub eagle_sync_handle: Option<Arc<EagleSyncHandle>>,
    /// Enabled by `on_setup` in interactive desktop sessions so unit tests and headless
    /// snapshots never spawn OS filesystem watchers unless they opt in.
    pub eagle_watcher_enabled: bool,
    /// Live background watcher on the open adopted Eagle `.library` (dropped automatically on
    /// library switch, read-only lock or toggling Auto-Sync off).
    pub eagle_watcher: Option<Arc<crate::library::eagle_sync::EagleWatcherHandle>>,
    /// Incremental sync reports pushed by `eagle_watcher`, drained on the UI thread in
    /// [`DesktopState::drain_eagle_sync_job`].
    pub eagle_watch_inbox: Arc<Mutex<Vec<EagleSyncSummary>>>,
    /// Off-thread login-item registration (Start at Boot), drained by
    /// [`DesktopState::drain_login_item_job`].
    pub login_item_job: Option<JobSlot<crate::tray_app::LoginItemOutcome>>,
    /// Why the last Start at Boot change did not fully apply (needs approval, unsupported, or
    /// failed), shown under the Settings toggle until the next change.
    pub login_item_status_note: Option<String>,
    /// Visual presentation metadata (optional; empty defaults keep minimal tests clean).
    pub sidebar_collapsed: bool,
    pub sidebar_smart_folders_collapsed: bool,
    pub sidebar_tag_groups_collapsed: bool,
    pub sidebar_pinned_collapsed: bool,
    /// The Folders section's tree is folded away (its header keeps the count and the `+`).
    pub sidebar_folders_collapsed: bool,
    pub thumb_scale: f32,
    pub hovered_set: Option<FolderId>,
    pub hovered_suggested_tag: Option<TagId>,
    /// 1-based rating star currently hovered in the Inspector (single or batch) for half-active
    /// hover preview before click locks it in.
    pub hovered_rating_star: Option<u8>,
    pub recent_count: u32,
    pub unsorted_count: u32,
    pub favourites_count: u32,
    pub tagging_status: Option<String>,
    /// Set when a real library database exists but could not be opened; the footer shows it as
    /// an error so the demo library is never mistaken for the user's own.
    pub library_open_error: Option<String>,
    /// Set while the library opens on a worker at launch (see `library_launch`): the window
    /// shows "Preparing library…" instead of the library.
    pub library_preparing: Option<crate::library_launch::LibraryPreparing>,
    pub library_open_job: Option<crate::library_launch::LibraryOpenJob>,
    pub folder_meta: HashMap<FolderId, FolderDisplayMeta>,
    pub item_media_paths: HashMap<ItemId, (PathBuf, u8)>,
    pub tag_catalog: HashMap<TagId, TagDisplayInfo>,
    pub tag_groups: Vec<TagGroup>,
    pub tag_group_members: HashMap<TagGroupId, Vec<TagId>>,
    /// Direct parent of each child tag (`tag_id -> parent_tag_id`; root tags are absent).
    pub tag_parents: HashMap<TagId, TagId>,
    /// Active, non-locked recursive item count per tag (including descendant tags).
    pub tag_recursive_counts: HashMap<TagId, u32>,
    /// Bumped whenever `tag_recursive_counts` changes (for tag picker and sidebar row caches).
    pub tag_counts_rev: u64,
    /// Monotonic generation for async `TagRecursiveCounts` deliveries; bumped on clear/refresh so
    /// stale pre-lock or pre-switch results are dropped when they arrive late.
    pub tag_counts_generation: u64,
    /// Bumped whenever `tag_catalog`, `tag_parents`, `tag_groups`, `tag_recursive_counts`, or
    /// `sidebar_tags_expanded` changes, so `flatten_visible_tag_rows` only rebuilds on edits.
    pub tag_tree_rev: u64,
    /// Whether the collapsible "Tags" hierarchy section in the sidebar is collapsed.
    pub sidebar_tags_collapsed: bool,
    /// Parent tags currently expanded in the sidebar tag tree.
    pub sidebar_tags_expanded: HashSet<TagId>,
    /// Sidebar tag row currently hovered by a dragged tag.
    pub tag_drop_hover: Option<TagId>,
    /// Whether the sidebar "Tags" header is hovered by a dragged tag (promote to root).
    pub tag_drop_root_hover: bool,
    /// Sections collapsed in the All Tags browser.
    pub collapsed_tag_groups: HashSet<TagSection>,
    /// Tag Group currently filtering the grid (from the sidebar or All Tags view).
    pub active_tag_group: Option<TagGroupId>,
    pub inspector_extra: Option<InspectorExtraMeta>,
    /// Whether the collapsible "Image text (OCR)" section in the docked inspector is collapsed.
    pub inspector_ocr_collapsed: bool,
    /// Item whose Inspector OCR text box is currently expanded past the default height cap.
    pub inspector_ocr_expanded_item: Option<ItemId>,
    /// Item currently running a manual "Re-run OCR" job on a background worker.
    pub ocr_running_item: Option<ItemId>,
    /// Test-only override for [`Self::ocr_backfill_status`] so Settings/Inspector UI tests stay
    /// deterministic regardless of host OCR packages.
    #[cfg(test)]
    pub ocr_status_override: Option<crate::library::OcrBackfillStatus>,

    // ── Live library & Eagle/Muse feature parity state ──────────────────────────────────
    /// Optional live local Phoenix SQLite library (100% read-only on source Eagle `.library`).
    pub live_library: Option<Arc<LiveLibrary>>,
    /// Human name of the active library (`Eagle.library` or `Demo Library`).
    pub library_name: String,
    /// Optional Rune waker stored by `AppSpec::setup` for async background thumbnail decoding.
    pub waker: Option<rune::Waker>,
    /// Monotonic id of the newest live query; older in-flight queries are discarded.
    pub query_generation: Arc<AtomicU64>,
    /// Finished background query stages waiting for the UI thread to apply them.
    pub query_inbox: Arc<Mutex<Vec<QueryDelivery>>>,
    /// The query the grid currently shows. A refresh with an equal query keeps the scroll
    /// position; only a changed query (folder, view, search, filter, sort) resets it.
    pub last_query: Option<LiveQuery>,
    /// Length of the first-paint page installed for the running query (so the full snapshot can
    /// keep those chunks); `0` when none was installed.
    pub first_page_len: usize,
    /// Muted video hover-scrub and the viewer's real-frame preview (see [`crate::video_scrub`]).
    pub scrub: ScrubHub,
    /// The scrub hub's change counter last painted; see [`ScrubHub::take_dirty`].
    pub last_scrub_epoch: u64,
    /// Hover-scrub preview strip across subfolder and set cards (see [`crate::folder_scrub`]).
    pub folder_scrub: FolderScrubHub,
    /// The folder scrub hub's change counter last painted.
    pub last_folder_scrub_epoch: u64,
    /// Cached justified packing of the current snapshot (see [`crate::grid_layout`]).
    pub layout_cache: RefCell<LayoutCache>,
    /// Geometry of the item canvas as last drawn: scroll-to-item, Home/End/PageUp/PageDown and
    /// the scrollbar drag work from it.
    pub scroll_geom: RefCell<Option<ScrollGeom>>,
    /// Original-file path resolutions the viewer asks for on every rebuild (see
    /// [`Self::viewer_original_path`]): the answer, found or not, and when it was resolved.
    pub viewer_paths: RefCell<HashMap<ItemId, (std::time::Instant, Option<PathBuf>)>>,
    /// A scroll offset (pixels) the canvas rebased to when its layout changed (mode, zoom, width,
    /// inspector toggle): drawn at once, written back to `viewport` by the next poll.
    pub pending_scroll: Cell<Option<f64>>,
    /// `true` while a background live query is in flight (interactive window only).
    pub loading_query: bool,
    /// Layout mode inside item grids (`Grid`, `Masonry`, `List`).
    pub layout_mode: LayoutMode,
    /// Aspect-ratio orientation filter (`Portrait`, `Landscape`, `Square`).
    pub orientation_filter: Option<OrientationFilter>,
    /// Toggleable Eagle filter bar visibility (`Ctrl+Shift+F`).
    pub filter_bar_open: bool,
    /// Smart-view filters: untagged items, unsorted items, trash, or All Tags browser.
    pub untagged_only: bool,
    pub unsorted_only: bool,
    pub trash_view: bool,
    pub tags_browser_open: bool,
    pub untagged_count: u32,
    pub trash_count: u32,
    /// What Empty Trash would delete and leave, read off the UI thread when the dialog opens
    /// (`None` until it arrives). The dialog states these real numbers, not `trash_count`.
    pub trash_plan: Option<crate::library::EmptyTrashPlan>,
    /// Why the Empty Trash count failed (the dialog shows it and cannot be confirmed).
    pub trash_plan_error: Option<String>,
    /// An Empty Trash run is in flight on its worker.
    pub trash_emptying: bool,
    /// Bound text editors for inline toolbar search, sidebar filter, and inspector fields.
    pub search_edit: TextEdit,
    pub sidebar_filter_query: String,
    pub sidebar_filter_edit: TextEdit,
    pub inspector_tag_input: String,
    pub inspector_tag_edit: TextEdit,
    pub inspector_note_input: String,
    pub inspector_note_edit: TextEdit,
    pub inspector_url_input: String,
    pub inspector_url_edit: TextEdit,
    pub inspector_name_input: String,
    pub inspector_name_edit: TextEdit,
    pub inspector_editing_name: bool,
    /// Viewer fullscreen, chrome-hide, transform, slideshow, inspector, and side-by-side compare.
    pub viewer_fullscreen: bool,
    pub viewer_chrome_hidden: bool,
    /// Transient mouse click-through overlay mode (never persisted across restarts).
    pub click_through: bool,
    /// Set during an active window-opacity slider drag until `Phase::Up` flushes `save_prefs()`.
    pub opacity_slider_dirty: bool,
    /// Non-destructive per-item image edits (orientation + crop), keyed by item. Sparse: only
    /// edited items are present. Loaded from the library when it attaches, applied wherever
    /// the picture is shown (viewer, grid, inspector, filmstrip, exports).
    pub item_edits: HashMap<ItemId, phoenix_core::ItemEdit>,
    /// Viewer editing session state: crop box, stage background, colour picker, tool menus.
    pub viewer_edit: crate::viewer::edit::ViewerEditState,
    /// Comment editing: the inspector's drafts, the selected comment, region drawing.
    pub comments: crate::comments_ui::CommentsUi,
    pub viewer_slideshow: bool,
    pub viewer_slideshow_last_s: f64,
    pub viewer_slideshow_interval_s: f64,
    pub viewer_slideshow_loop: bool,
    pub viewer_slideshow_shuffle: bool,
    pub viewer_slideshow_auto_hide: bool,
    pub viewer_slideshow_menu_open: bool,
    pub viewer_inspector_open: bool,
    pub viewer_compare_item: Option<ItemId>,
    /// Resizable sidebar widths (points, clamped to safe min/max so content is never cut off).
    pub sidebar_width: f32,
    pub inspector_width: f32,
    pub assistant_width: f32,
    /// Anchored popover menus (optional Filter trigger anchor, expanded Subfolders grid).
    pub filter_popover_anchor: Option<String>,
    pub subfolders_expanded: bool,
    /// Whether the subfolder browser strip/rail is completely hidden in mixed folder views.
    pub subfolders_hidden: bool,
    /// Height of the open folder view (strip and items together) as last laid out; the
    /// top / bottom subfolder panel clamps its dragged height against it.
    pub folder_view_height: f32,
    /// The subfolder panel's size along its split axis as last laid out (a drag starts there).
    pub subfolder_panel_extent: f32,
    /// The saved size of the subfolder panel when a divider drag began (Esc restores it).
    pub subfolder_drag_origin: Option<f32>,
    /// Whether the subfolder panel was expanded when a divider drag began (Esc restores it).
    pub subfolder_drag_expanded_origin: bool,
    /// Whether the active divider drag actually changed the size or expansion state.
    pub subfolder_drag_changed: bool,
    /// Width the side-docked subfolder panel (and its divider) took from the item grid this
    /// frame; `grid_content_width` subtracts it. Rebuilt every frame by the folder view.
    pub side_dock_reserved: Cell<f32>,
    /// Multi-thread AI Assistant state (switch, rename, fork, edit, delete, revert).
    pub assistant_threads: Vec<AssistantThread>,
    pub active_assistant_thread: usize,
    pub assistant_threads_open: bool,
    pub assistant_editing_index: Option<usize>,
    pub assistant_renaming_thread: bool,
    /// The message action armed by its first click: `(message index, action)`. Cleared by
    /// Confirm, Cancel, a later click on the armed chip, and every transcript change ([`crate::assistant::sync_active_thread`]).
    pub assistant_confirm: Option<(usize, AssistantConfirm)>,
    /// When [`Self::assistant_confirm`] was armed: its Confirm chip ignores clicks for a moment
    /// after, so the second click of a double click can never confirm.
    pub assistant_confirm_armed_at: Option<std::time::Instant>,
    /// The last deleted thread, until the toast's Undo restores it or another is deleted.
    pub assistant_deleted_thread: Option<DeletedAssistantThread>,
    pub assistant_rename_input: String,
    pub assistant_rename_edit: TextEdit,
    /// Saved Eagle-style Smart Folders.
    pub smart_folders: Vec<SmartFolderPreset>,
    /// Imported Eagle presets → the Eagle rules their import dropped (sidebar tooltip).
    pub smart_folder_notes: HashMap<String, String>,
    /// Eagle smart folders the import could not carry over (Smart Folders header tooltip).
    pub smart_folder_skipped: Vec<String>,
    /// Presets (id → stored JSON) as last loaded from or saved to the library. A save keeps
    /// stored presets outside this map (another writer, the Eagle sync or the daemon's API,
    /// added them after the load), and a preset unchanged since then takes the stored version,
    /// so an update or delete made through the API is not saved over.
    pub smart_folders_known: HashMap<String, serde_json::Value>,
    /// The database a desktop adoption just produced: once that library is installed, say
    /// what the Eagle smart-folder import did (the CLI's own report goes nowhere a user
    /// looks). Keyed by path so a failed open never announces it for another library.
    pub announce_smart_folder_import: Option<PathBuf>,
    /// The preset the Rename Smart Folder dialog renames.
    pub dialog_smart_folder: Option<String>,
    /// Item count per Smart Folder id, computed off the UI thread from the warm catalog and
    /// refreshed whenever the catalog or the presets change (see
    /// [`Self::poll_smart_folder_counts`]). A folder without an entry shows no count.
    pub smart_folder_counts: HashMap<String, u32>,
    pub(crate) smart_counts_key: Option<(i64, u64, usize, usize, u64)>,
    pub(crate) smart_counts_started: Option<std::time::Instant>,
    pub smart_counts_worker: Arc<CoalescingWorker>,
    pub active_smart_folder: Option<String>,

    // ── Generic folder browsing, navigation history & Suzaku UX state ───────────────────
    /// Show items of descendant folders too when a folder is open (Eagle default).
    pub include_subfolders: bool,
    /// Show filename + `W × H` under thumbnails.
    pub show_captions: bool,
    /// Bottom-of-sidebar folder filter.
    pub folder_filter_query: String,
    pub folder_filter_edit: TextEdit,
    pub active_color_filter: Option<ColorFilterBucket>,
    /// Filters beyond `filter` (date, size, resolution, ratio, notes / URL, folders, exact
    /// ratings, custom colour, image search) plus the search-box scope (persisted separately).
    pub extra: crate::filters::ExtraQuery,
    /// Filter popovers' inputs, pickers and image-search status.
    pub filter_ui: crate::filter_ui::FilterUi,
    /// Token of the newest image search (older finished searches are dropped).
    pub image_search_token: u64,
    /// Generation guard for off-thread SigLIP2 `Visual meaning` text encoding.
    pub semantic_query_generation: u64,
    /// Natural-language text of the active/in-flight `Visual meaning` query.
    pub semantic_query_text: String,
    /// `true` while an off-thread SigLIP2 text-encoding job is running.
    pub semantic_busy: bool,
    /// Non-blocking status/setup hint displayed when `Visual meaning` needs setup or has no index.
    pub semantic_note: Option<String>,
    /// Inline confirmation toggle for clearing the SigLIP2 embedding index in AI Settings.
    pub siglip2_clear_confirm: bool,
    /// Notes under tiles (View → Annotation), fetched in batches off the UI thread.
    pub annotations: Arc<crate::annotation_cache::AnnotationCache>,
    pub duplicate_groups: Vec<DuplicateGroup>,
    pub smart_folder_editor_open: bool,
    pub smart_folder_editing_id: Option<String>,
    /// Inline two-step confirmation flag for `Clear Rules` inside the Smart Folder editor.
    pub smart_folder_clear_confirm: bool,
    pub smart_folder_draft: SmartFolderPreset,
    pub smart_folder_draft_name: String,
    pub smart_folder_draft_edit: TextEdit,
    pub smart_folder_tag_input: String,
    pub smart_folder_tag_edit: TextEdit,
    pub smart_folder_exclude_tag_input: String,
    pub smart_folder_exclude_tag_edit: TextEdit,
    pub smart_folder_ext_input: String,
    pub smart_folder_ext_edit: TextEdit,
    pub smart_folder_query_edit: TextEdit,
    pub smart_folder_note_edit: TextEdit,
    pub smart_folder_url_edit: TextEdit,
    pub smart_folder_exif_edits: crate::filters::ExifFilterEdits,
    /// Eagle password-protected folders unlocked during this session, bound to the verified
    /// password's [`phoenix_core::folder_lock::VerifierFingerprint`] so password rotation or
    /// clearing immediately revokes active unlocks.
    pub unlocked_folders: HashMap<FolderId, phoenix_core::folder_lock::VerifierFingerprint>,
    pub folder_unlock_input: String,
    pub folder_unlock_edit: TextEdit,
    pub folder_unlock_error: Option<String>,
    pub folder_unlock_busy: bool,
    pub folder_unlock_job: Arc<
        Mutex<
            Option<(
                FolderId,
                phoenix_core::folder_lock::VerifierFingerprint,
                bool,
            )>,
        >,
    >,
    /// Multi-selection Inspector batch editors (notes, source URL, folder assignment).
    pub batch_note_input: String,
    pub batch_note_edit: TextEdit,
    pub batch_url_input: String,
    pub batch_url_edit: TextEdit,
    pub batch_folder_input: String,
    pub batch_folder_edit: TextEdit,
    /// Fingerprint of the `multi_selection` that the batch drafts above belong to.
    pub batch_edits_selection: Option<u64>,
    pub pairing_modal_open: bool,
    pub pairing_uri: Option<String>,
    pub pairing_urls: Vec<String>,
    pub pairing_custom_url: String,
    pub pairing_url_edit: TextEdit,
    pub pairing_lan_enabled: bool,
    pub pairing_daemon_reachable: bool,
    pub pairing_busy: bool,
    pub pairing_error: Option<String>,
    /// Paired mobile devices reported by the local daemon (shown in Settings → MCP & Mobile Sync).
    pub paired_devices: Vec<crate::library::PairedDeviceInfo>,
    pub paired_devices_loading: bool,
    pub paired_devices_error: Option<String>,
    /// Inline two-step revoke confirmation target (`device.id`) in Settings.
    pub paired_device_confirm_revoke: Option<String>,
    /// Device currently being revoked off the UI thread (`device.id`).
    pub paired_device_revoking: Option<String>,
    /// Monotonic counter so stale paired-device list replies never overwrite newer updates.
    pub paired_devices_gen: u64,
    /// When the tray next asks the local server for its status (`None`: right away).
    pub server_status_due: Option<std::time::Instant>,
    /// A tray status probe is on its way.
    pub server_status_in_flight: bool,
    /// Monotonic counter bumped on explicit pairing requests/replies so stale probes never overwrite them.
    pub server_status_gen: u64,
    /// Startup retry budget before falling back to [`SERVER_STATUS_EVERY`].
    pub server_status_startup_retries: u8,
    /// Background task progress (`label`, `0.0..=1.0`) shown as a bottom progress bar.
    pub progress_banner: Option<(String, f32)>,
    /// `true` while the active `progress_banner` belongs to a cancellable export job.
    pub progress_cancellable: bool,
    /// Folder the sidebar/folder-bar context menu currently targets.
    pub folder_context_target: Option<FolderId>,
    /// Direct child folders of the open folder, for the compact Subfolders bar.
    pub active_subfolders: Vec<FolderId>,
    pub nav_back: Vec<NavSnapshot>,
    pub nav_forward: Vec<NavSnapshot>,

    // ── Undo / Redo, dialogs and background tasks ───────────────────────────────────────
    /// Bounded history of desktop edits (`Ctrl+Z` / `Ctrl+Shift+Z`), mirrored into the open
    /// library's `desktop_undo_journal` so it survives a restart.
    pub undo: UndoStack,
    /// Set by an Undo / Redo step that deletes something (a tag, a folder, an import's
    /// folders): the opposite direction recaptured from what it deleted (`Some(None)` when it
    /// was too large to keep). The history swaps it into the step.
    pub(crate) fresh_inverse: Option<Option<crate::undo::Edit>>,
    /// The modal dialog that is open (folder rename / move / delete, tags, Empty Trash, Quick
    /// Move, the shortcut sheet, import by path), if any.
    pub dialog: Option<Dialog>,
    /// The Sync to Eagle flow (see `eagle_writeback`).
    pub eagle_writeback: crate::eagle_writeback::EagleWriteback,
    /// A stand-in storage layout for `--snap` scenes (the Library Storage card).
    pub storage_view_override: Option<crate::settings::StorageView>,
    /// The dialog's text field and its mirrored text.
    pub dialog_edit: TextEdit,
    pub dialog_text: String,
    pub(crate) image_export: Option<crate::ops::image_export::Options>,
    pub(crate) batch_rename: crate::dialogs::batch_rename::Draft,
    pub(crate) originals: crate::dialogs::originals::Draft,
    /// Highlighted row of a picker dialog (Move to Folder, Quick Move, Merge Tag).
    pub dialog_pick: usize,
    /// Tag group dialog: the chosen colour (`#RRGGBB`).
    pub dialog_color: Option<String>,
    /// `true` while an import or export runs off-thread.
    pub task_busy: bool,
    /// Files are being dragged over the window (drop-to-import hint).
    pub drop_hover: bool,

    // ── Desktop Settings, Autocomplete, Breadcrumbs, Loupe, Plugins & Studio ────────────
    /// Persistent user settings (`<data_dir>/desktop_settings.json`).
    pub prefs: DesktopPreferences,
    pub updates: crate::updates::Updates,
    /// Unified Settings modal (`Ctrl+,` or header/sidebar gear button).
    pub settings_open: bool,
    pub settings_tab: SettingsTab,
    /// Expanded state of the Language dropdown inside Settings → General.
    pub settings_language_open: bool,
    pub settings_filter_edit: TextEdit,
    pub settings_accent_hex_edit: TextEdit,
    pub settings_bg_hex_edit: TextEdit,
    pub settings_surface_hex_edit: TextEdit,
    /// When set, the next non-modifier keypress rebinds this shortcut inside Settings → Shortcuts.
    pub capturing_shortcut: Option<ShortcutAction>,
    /// Independently toggleable docked live Viewer side pane beside the Inspector.
    pub viewer_pane_open: bool,
    pub viewer_pane_width: f32,
    /// True while the Viewer is detached into a second shared-state OS window.
    pub viewer_detached: bool,
    /// Independent fullscreen state for the detached Viewer OS window (never collides with main).
    pub detached_viewer_fullscreen: bool,
    /// Handle to the live detached Viewer OS window (when open).
    pub detached_viewer_handle: Option<rune::WindowHandle>,
    /// True while the pointer hovers the video stage (keeps overlay controls revealed).
    pub viewer_video_hovering: bool,
    /// Live toolbar search focus & autocomplete dropdown state.
    pub search_focused: bool,
    pub search_autocomplete_open: bool,
    /// True while the pointer hovers the search autocomplete dropdown so clicks register cleanly.
    pub search_ac_hovered: bool,
    /// True only after the user explicitly pressed Down/Up in the search autocomplete list.
    pub search_ac_navigated: bool,
    pub search_ac_index: usize,
    /// Cached autocomplete results so `search_autocomplete_popover` never rescans 54k folders per frame.
    pub search_ac_cache: Vec<SearchSuggestion>,
    /// Cache key `(query, tag_count, folder_count)` for `search_ac_cache`.
    pub search_ac_cache_key: (String, usize, usize),
    /// True when sticky multiselect was explicitly armed by manual Ctrl/Shift picks (never `Ctrl+A`).
    pub sticky_multiselect_armed: bool,
    /// Highlighted row index inside the `Ctrl+K` Command Palette.
    pub palette_selected: usize,
    /// Breadcrumb `…` hover/click full ancestry path popover.
    pub crumb_popover_open: bool,
    /// Viewer Loupe magnifier state (`L` toggle / hold `Z`).
    pub viewer_loupe_active: bool,
    pub viewer_loupe_hovering: bool,
    pub viewer_loupe_pos: (f32, f32),
    /// Active Inspector RGB histogram channel selector (`C / R / G / B / L`).
    pub histogram_channel: HistogramChannel,
    /// Selection floating island interactive star hover preview + quick-tag popover.
    pub hovered_island_star: Option<u8>,
    pub island_tag_popover_open: bool,
    pub island_tag_edit: TextEdit,
    /// Unified Right Studio mode (`Info` vs `Assistant`) and optional side-by-side split.
    pub right_studio_tab: RightStudioTab,
    pub right_studio_split: bool,
    /// Expanded plugin configuration card ID inside Settings -> Plugins.
    pub plugin_config_expanded: Option<String>,
    /// Tools the background server's MCP endpoint listed on the last status probe; `None` while
    /// unknown or unreachable (see [`DesktopState::mcp_status`]).
    pub mcp_tool_count: Option<usize>,
    /// Whether a background status probe has landed yet; before that the MCP status is
    /// "Checking", not "Not responding".
    pub mcp_status_probed: bool,

    // ── Viewer idle fade, per-folder sort, folder notes & settings probes ───────────────
    /// Latest poll clock (seconds) seen by the Viewer, used to stamp pointer movement.
    pub viewer_clock_s: f64,
    /// Poll clock of the last pointer movement over the video stage (fullscreen idle fade).
    pub last_viewer_pointer_move_s: f64,
    /// Folder whose remembered sort is currently applied (`None` = the library-wide sort).
    pub sort_owner_folder: Option<FolderId>,
    /// The library-wide sort to restore when leaving a folder with a remembered sort.
    pub base_sort: Option<SortOrder>,
    /// Inspector folder notes editor and the folder it was loaded for.
    pub folder_description_edit: TextEdit,
    pub folder_description_target: Option<FolderId>,
    /// Header plugin toolbar-actions menu.
    pub plugin_toolbar_menu_open: bool,
    /// The Plugins button's runner popover (plugins that have a panel).
    pub runner_popover_open: bool,
    /// The plugin whose runner panel is open (`autotagger::PLUGIN_ID` = the Autotagger panel).
    pub runner_panel: Option<String>,
    /// The Autotagger panel's state.
    pub tagger_panel: crate::autotagger::TaggerPanel,
    /// The log tail of a runner panel is expanded.
    pub runner_log_open: bool,
    /// Last elapsed time displayed on a visible plugin job card.
    pub runner_elapsed: Option<u64>,
    /// Auto-Import runtime (watched-folder watchers and the in-flight import flag).
    pub auto_import: crate::auto_import::AutoImportRuntime,
    /// Smart Auto-Filing rules UI state (Preferences → Auto-Filing).
    pub auto_filing: crate::auto_filing_ui::AutoFilingUiState,
    /// Password lock runtime (`app_lock.rs`).
    pub lock: crate::app_lock::LockRuntime,
    /// Add-provider form of Preferences → AI Models.
    pub ai_form: crate::ai_models::AiModelForm,
    /// Where the off-thread AI config read lands (per window state).
    pub ai_import_slot: crate::ai_models::ImportSlot,
    /// Worker-shared AI state (downloads, the local server, connection tests); see `ai_settings`.
    pub ai_rt: crate::ai_settings::AiRuntime,
    /// UI-thread AI settings state (key store, open model picker, models folder).
    pub ai_ui: crate::ai_settings::AiUi,
    /// The running model-backed assistant answer (see `assistant_llm`).
    pub assistant_rt: crate::assistant_llm::AssistantRuntime,
    /// Hamburger app menu runtime (`app_menu.rs`).
    pub app_menu: crate::app_menu::AppMenuRuntime,
    pub popup: Option<rune::PopupMenuRequest>,
    pub detached_popup: Option<crate::popup::DetachedPopup>,
    /// The item the Viewer filmstrip was last scrolled to (revealed once per selection).
    pub filmstrip_revealed: Option<ItemId>,
    /// Last item revealed in the detached Viewer window's filmstrip, tracked separately from
    /// `filmstrip_revealed` so the main and detached window polls never race each other.
    pub detached_filmstrip_revealed: Option<ItemId>,
    /// Saved Actions (reusable multi-step workflows) and their panel / editor state.
    pub actions: crate::actions::ActionsState,
    /// Sidebar folder currently hovered during an item drag-and-drop.
    pub folder_drop_hover: Option<FolderId>,
    /// Grid tile and edge currently hovered during a manual-order drag-and-drop.
    pub tile_drop_hover: Option<crate::library::TileDropHover>,
    /// Bit set of the overlays open at the last arbitration (see `overlays.rs`).
    pub overlay_seen: u32,
    /// The local review and its worker belong only to this library.
    pub(crate) tag_review: Option<crate::tag_review::Review>,
    pub(crate) pending_tag_review: Vec<ItemId>,
    /// PureRef-style Reference Moodboards / Canvas Mode (`board.rs`).
    pub board: crate::board::BoardUiState,
}

/// Mousewheel action inside the full-bleed Viewer (persisted in Settings; default: Zoom).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ViewerWheelMode {
    /// Mousewheel zooms in/out; `Ctrl/Alt+Wheel` steps previous/next item.
    #[default]
    Zoom,
    /// Mousewheel steps previous/next item; `Ctrl/Alt+Wheel` zooms in/out.
    Navigate,
}

/// Active channel in the Inspector multi-channel RGB histogram.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HistogramChannel {
    #[default]
    Combined,
    Red,
    Green,
    Blue,
    Luma,
}

/// Left-rail navigation tab inside the unified Settings modal (`Ctrl+,`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    General,
    Appearance,
    Viewer,
    AutoTagging,
    Plugins,
    McpAndSync,
    Shortcuts,
    Sidebar,
    Controls,
    Notifications,
    Password,
    AutoImport,
    AutoFiling,
    Backup,
    AiModels,
    Developer,
}

/// Active mode in the unified Right Studio dock (`Info` vs `Assistant`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RightStudioTab {
    #[default]
    Info,
    Assistant,
}

/// The MCP server's state as Settings shows it (status light, sidebar dot, status text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpStatus {
    /// Turned off in Settings: agents are refused.
    Off,
    /// Turned on, and no status probe has answered yet.
    Checking,
    /// Turned on, but the background server did not answer the last status probe.
    NotResponding,
    /// Turned on and the background server's MCP endpoint answered.
    Live,
}

/// Write-safety policy advertised by the always-on MCP server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum McpWriteMode {
    ReadOnly,
    #[default]
    ProposeChangeSet,
    DirectControl,
}

/// One autocomplete suggestion under the live toolbar search field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchSuggestionKind {
    Tag {
        id: TagId,
        group: String,
        count: u32,
    },
    Folder {
        id: FolderId,
        ancestors: String,
        count: u32,
    },
    Operator {
        insert: String,
        hint: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSuggestion {
    pub label: String,
    pub match_start: usize,
    pub match_end: usize,
    pub kind: SearchSuggestionKind,
}

/// Filter linked to the top-center `status_toast` so clicking × on either clears both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastFilterLink {
    Tag(TagId),
    ColorBin(u8),
}

/// Built-in studio theme presets selectable in Settings → Appearance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ThemePreset {
    #[default]
    ObsidianStudio,
    MidnightSlate,
    WarmDarkroom,
    OledBlack,
    OledMidnight,
    NordicNight,
    MuseumAlabaster,
    WarmPaper,
    SoftSlateLight,
}

impl ThemePreset {
    pub const ALL: &'static [ThemePreset] = &[
        ThemePreset::ObsidianStudio,
        ThemePreset::MidnightSlate,
        ThemePreset::WarmDarkroom,
        ThemePreset::OledBlack,
        ThemePreset::OledMidnight,
        ThemePreset::NordicNight,
        ThemePreset::MuseumAlabaster,
        ThemePreset::WarmPaper,
        ThemePreset::SoftSlateLight,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::ObsidianStudio => "Obsidian Studio",
            Self::MidnightSlate => "Midnight Slate",
            Self::WarmDarkroom => "Warm Darkroom",
            Self::OledBlack => "OLED Pitch Black",
            Self::OledMidnight => "Pure OLED Midnight",
            Self::NordicNight => "Nordic Night",
            Self::MuseumAlabaster => "Museum Alabaster",
            Self::WarmPaper => "Warm Paper",
            Self::SoftSlateLight => "Soft Slate Light",
        }
    }

    pub fn is_dark(self) -> bool {
        !matches!(
            self,
            Self::MuseumAlabaster | Self::WarmPaper | Self::SoftSlateLight
        )
    }

    /// Keep the selected preset in preferences. The opposite appearance
    /// borrows its closest companion until the user switches back.
    pub fn in_mode(self, dark: bool) -> Self {
        use ThemePreset::*;
        match (self, dark) {
            (WarmPaper, true) => WarmDarkroom,
            (WarmDarkroom, false) => WarmPaper,
            (SoftSlateLight, true) => MidnightSlate,
            (MidnightSlate | NordicNight | OledBlack, false) => SoftSlateLight,
            (MuseumAlabaster, true) => ObsidianStudio,
            (ObsidianStudio | OledMidnight, false) => MuseumAlabaster,
            _ => self,
        }
    }

    /// Preview swatch colors `(bg, surface, accent)` for the Appearance preset picker.
    pub fn preview_hex(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::ObsidianStudio => ("#0A0A0B", "#1E1E20", "#FF8564"),
            Self::MidnightSlate => ("#0B1120", "#131C31", "#38BDF8"),
            Self::WarmDarkroom => ("#12100E", "#1C1917", "#F59E0B"),
            Self::OledBlack => ("#000000", "#0A0A0D", "#60A5FA"),
            Self::OledMidnight => ("#000000", "#0C0C0E", "#FF8564"),
            Self::NordicNight => ("#1B2029", "#242B37", "#81A1C1"),
            Self::MuseumAlabaster => ("#E0DDD8", "#FDFCFA", "#AC3217"),
            Self::WarmPaper => ("#F0ECE4", "#FAF8F4", "#D97706"),
            Self::SoftSlateLight => ("#E2E8F0", "#F8FAFC", "#4F46E5"),
        }
    }
}

/// User-rebindable keyboard shortcut actions persisted in `DesktopPreferences.shortcuts`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum ShortcutAction {
    OpenViewer,
    ToggleViewerPane,
    DetachViewer,
    ToggleFullscreen,
    ToggleInspector,
    ToggleAssistant,
    ToggleCaptions,
    ToggleFavorite,
    QuickMove,
    ToggleLoupe,
    ToggleTheme,
    RotateImage,
    FlipHorizontal,
    ToggleSlideshow,
    CommandPalette,
    ToggleFilterBar,
    OpenSettings,
    ImportFiles,
    FocusSearch,
    LockNow,
    QuickSwitcher,
    OpenActions,
    RotateImageLeft,
    FlipVertical,
    CropImage,
    ResetImageEdits,
    AnnotateImage,
    PickColor,
    CycleStageBackground,
    ToggleGrayscale,
    /// Smaller thumbnails: one column more (`+` always means more columns). Saved bindings under
    /// the pre-release name `GridZoomOut` (which also meant more columns) keep working.
    #[serde(alias = "GridZoomOut")]
    GridMoreColumns,
    /// Bigger thumbnails: one column fewer. Answers to the pre-release name `GridZoomIn`.
    #[serde(alias = "GridZoomIn")]
    GridFewerColumns,
    /// Raise main-window opacity by one step (`+10%`, up to `100%`).
    WindowOpacityUp,
    /// Lower main-window opacity by one step (`-10%`, down to `20%`).
    WindowOpacityDown,
    /// Toggle transient click-through overlay mode (requires live system tray).
    ToggleClickThrough,
}

impl ShortcutAction {
    /// Whether builds before the Quick Switcher / lock / image-edit actions (`d858214` and
    /// older) have this variant. Their strict parse of `shortcuts` fails on any other key.
    pub fn known_to_older_builds(self) -> bool {
        matches!(
            self,
            Self::OpenViewer
                | Self::ToggleViewerPane
                | Self::DetachViewer
                | Self::ToggleFullscreen
                | Self::ToggleInspector
                | Self::ToggleAssistant
                | Self::ToggleCaptions
                | Self::ToggleFavorite
                | Self::QuickMove
                | Self::ToggleLoupe
                | Self::ToggleTheme
                | Self::RotateImage
                | Self::FlipHorizontal
                | Self::ToggleSlideshow
                | Self::CommandPalette
                | Self::ToggleFilterBar
                | Self::OpenSettings
                | Self::ImportFiles
                | Self::FocusSearch
        )
    }

    pub const ALL: &'static [ShortcutAction] = &[
        ShortcutAction::OpenViewer,
        ShortcutAction::ToggleViewerPane,
        ShortcutAction::DetachViewer,
        ShortcutAction::ToggleFullscreen,
        ShortcutAction::ToggleInspector,
        ShortcutAction::ToggleAssistant,
        ShortcutAction::ToggleCaptions,
        ShortcutAction::ToggleFavorite,
        ShortcutAction::QuickMove,
        ShortcutAction::ToggleLoupe,
        ShortcutAction::ToggleTheme,
        ShortcutAction::RotateImage,
        ShortcutAction::FlipHorizontal,
        ShortcutAction::ToggleSlideshow,
        ShortcutAction::CommandPalette,
        ShortcutAction::ToggleFilterBar,
        ShortcutAction::OpenSettings,
        ShortcutAction::ImportFiles,
        ShortcutAction::FocusSearch,
        ShortcutAction::LockNow,
        ShortcutAction::QuickSwitcher,
        ShortcutAction::OpenActions,
        ShortcutAction::RotateImageLeft,
        ShortcutAction::FlipVertical,
        ShortcutAction::CropImage,
        ShortcutAction::ResetImageEdits,
        ShortcutAction::AnnotateImage,
        ShortcutAction::PickColor,
        ShortcutAction::CycleStageBackground,
        ShortcutAction::ToggleGrayscale,
        ShortcutAction::GridMoreColumns,
        ShortcutAction::GridFewerColumns,
        ShortcutAction::WindowOpacityUp,
        ShortcutAction::WindowOpacityDown,
        ShortcutAction::ToggleClickThrough,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenViewer => "Open / Close Viewer (Play/Pause Video)",
            Self::ToggleViewerPane => "Toggle Docked Viewer Sidebar",
            Self::DetachViewer => "Detach Viewer to Window",
            Self::ToggleFullscreen => "Toggle Fullscreen",
            Self::ToggleInspector => "Toggle Info Inspector",
            Self::ToggleAssistant => "Toggle AI Assistant",
            Self::ToggleCaptions => "Toggle Grid Captions",
            Self::ToggleFavorite => "Toggle Favorite",
            Self::QuickMove => "Move / Assign Selected to Folder",
            Self::ToggleLoupe => "Toggle Viewer Loupe Magnifier",
            Self::ToggleTheme => "Toggle Dark / Light Mode",
            Self::RotateImage => "Rotate 90° CW (Viewer) / Random Folder",
            Self::FlipHorizontal => "Flip Horizontal (Viewer)",
            Self::ToggleSlideshow => "Toggle Slideshow (Viewer)",
            Self::CommandPalette => "Open Command Palette",
            Self::ToggleFilterBar => "Toggle Filter Bar",
            Self::OpenSettings => "Open Settings",
            Self::ImportFiles => "Import Files…",
            Self::FocusSearch => "Focus Search & Autocomplete",
            Self::LockNow => "Lock Now (Password Lock)",
            Self::QuickSwitcher => "Open Quick Switcher",
            Self::OpenActions => "Open Actions",
            Self::RotateImageLeft => "Rotate 90° CCW (Viewer)",
            Self::FlipVertical => "Flip Vertical (Viewer)",
            Self::CropImage => "Crop Image (Viewer)",
            Self::ResetImageEdits => "Reset Image Edits (Viewer)",
            Self::AnnotateImage => "Add a Note (Viewer)",
            Self::PickColor => "Pick a Colour from the Image (Viewer)",
            Self::CycleStageBackground => "Cycle Viewer Background",
            Self::ToggleGrayscale => "Toggle Grayscale (Viewer)",
            Self::GridMoreColumns => "More Columns",
            Self::GridFewerColumns => "Fewer Columns",
            Self::WindowOpacityUp => "Increase Window Opacity",
            Self::WindowOpacityDown => "Decrease Window Opacity",
            Self::ToggleClickThrough => "Toggle Click-Through Overlay",
        }
    }

    pub fn default_chord(self) -> KeyChord {
        match self {
            Self::OpenViewer => KeyChord::plain("Space"),
            Self::ToggleViewerPane => KeyChord::plain("V"),
            Self::DetachViewer => KeyChord::shift("V"),
            Self::ToggleFullscreen => KeyChord::plain("F"),
            Self::ToggleInspector => KeyChord::plain("I"),
            Self::ToggleAssistant => KeyChord::plain("A"),
            Self::ToggleCaptions => KeyChord::plain("C"),
            Self::ToggleFavorite => KeyChord::plain("L"),
            Self::QuickMove => KeyChord::plain("M"),
            Self::ToggleLoupe => KeyChord::plain("Z"),
            Self::ToggleTheme => KeyChord::plain("T"),
            Self::RotateImage => KeyChord::plain("R"),
            Self::FlipHorizontal => KeyChord::plain("H"),
            Self::ToggleSlideshow => KeyChord::plain("S"),
            Self::CommandPalette => KeyChord::ctrl("K"),
            Self::ToggleFilterBar => KeyChord::ctrl_shift("F"),
            Self::OpenSettings => KeyChord::ctrl(","),
            Self::ImportFiles => KeyChord::ctrl("I"),
            Self::FocusSearch => KeyChord::plain("/"),
            Self::LockNow => KeyChord {
                key: "L".to_string(),
                ctrl: true,
                shift: false,
                alt: true,
            },
            Self::QuickSwitcher => KeyChord::ctrl("J"),
            Self::OpenActions => KeyChord::ctrl_shift("K"),
            Self::RotateImageLeft => KeyChord::shift("R"),
            Self::FlipVertical => KeyChord::shift("H"),
            Self::CropImage => KeyChord::plain("X"),
            Self::ResetImageEdits => KeyChord {
                key: "R".to_string(),
                ctrl: true,
                shift: false,
                alt: true,
            },
            Self::AnnotateImage => KeyChord::plain("N"),
            Self::PickColor => KeyChord::plain("E"),
            Self::CycleStageBackground => KeyChord::plain("B"),
            Self::ToggleGrayscale => KeyChord::plain("G"),
            Self::GridMoreColumns => KeyChord::ctrl("="),
            Self::GridFewerColumns => KeyChord::ctrl("-"),
            Self::WindowOpacityUp => KeyChord {
                key: "Up".to_string(),
                ctrl: false,
                shift: true,
                alt: true,
            },
            Self::WindowOpacityDown => KeyChord {
                key: "Down".to_string(),
                ctrl: false,
                shift: true,
                alt: true,
            },
            Self::ToggleClickThrough => KeyChord {
                key: "T".to_string(),
                ctrl: false,
                shift: true,
                alt: true,
            },
        }
    }
}

/// Serializable keyboard chord (`Ctrl` represents Cmd on macOS and Ctrl on Windows/Linux).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct KeyChord {
    pub key: String,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
}

impl KeyChord {
    pub fn plain(key: &str) -> Self {
        Self {
            key: key.to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        }
    }

    pub fn shift(key: &str) -> Self {
        Self {
            key: key.to_string(),
            ctrl: false,
            shift: true,
            alt: false,
        }
    }

    pub fn ctrl(key: &str) -> Self {
        Self {
            key: key.to_string(),
            ctrl: true,
            shift: false,
            alt: false,
        }
    }

    pub fn ctrl_shift(key: &str) -> Self {
        Self {
            key: key.to_string(),
            ctrl: true,
            shift: true,
            alt: false,
        }
    }

    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        parts.push(self.key.as_str());
        parts.join("+")
    }

    /// Captures a user-pressed `rune::KeyEvent` into a bindable `KeyChord`.
    pub fn from_key_event(event: &rune::KeyEvent) -> Option<Self> {
        let primary = event.mods.cmd || event.mods.ctrl;
        let key_str = match &event.key {
            rune::Key::Enter => "Enter".to_string(),
            rune::Key::Tab => "Tab".to_string(),
            rune::Key::Backspace => "Backspace".to_string(),
            rune::Key::Delete => "Delete".to_string(),
            rune::Key::Left => "Left".to_string(),
            rune::Key::Right => "Right".to_string(),
            rune::Key::Up => "Up".to_string(),
            rune::Key::Down => "Down".to_string(),
            rune::Key::Home => "Home".to_string(),
            rune::Key::End => "End".to_string(),
            rune::Key::PageUp => "PageUp".to_string(),
            rune::Key::PageDown => "PageDown".to_string(),
            rune::Key::Function(n) => format!("F{n}"),
            rune::Key::Command(c) => c.to_ascii_uppercase().to_string(),
            rune::Key::Text(t) => {
                if t == " " {
                    "Space".to_string()
                } else if t.chars().count() == 1 {
                    let ch = t.chars().next()?;
                    if ch.is_ascii_alphabetic() {
                        ch.to_ascii_uppercase().to_string()
                    } else {
                        ch.to_string()
                    }
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        let shift = if key_str.len() == 1
            && key_str.as_bytes()[0].is_ascii_punctuation()
            && !primary
            && !event.mods.alt
        {
            false
        } else {
            event.mods.shift
        };
        Some(Self {
            key: key_str,
            ctrl: primary,
            shift,
            alt: event.mods.alt,
        })
    }

    pub fn matches(&self, event: &rune::KeyEvent) -> bool {
        let primary = event.mods.cmd || event.mods.ctrl;
        if self.ctrl != primary || self.alt != event.mods.alt {
            return false;
        }
        let is_punct = self.key.len() == 1 && self.key.as_bytes()[0].is_ascii_punctuation();
        if !is_punct && self.shift != event.mods.shift {
            return false;
        }
        match self.key.as_str() {
            "Space" => matches!(&event.key, rune::Key::Text(t) if t == " "),
            "Enter" => matches!(&event.key, rune::Key::Enter),
            "Tab" => matches!(&event.key, rune::Key::Tab),
            "Backspace" => matches!(&event.key, rune::Key::Backspace),
            "Delete" => matches!(&event.key, rune::Key::Delete),
            "Left" => matches!(&event.key, rune::Key::Left),
            "Right" => matches!(&event.key, rune::Key::Right),
            "Up" => matches!(&event.key, rune::Key::Up),
            "Down" => matches!(&event.key, rune::Key::Down),
            "Home" => matches!(&event.key, rune::Key::Home),
            "End" => matches!(&event.key, rune::Key::End),
            "PageUp" => matches!(&event.key, rune::Key::PageUp),
            "PageDown" => matches!(&event.key, rune::Key::PageDown),
            k if k.starts_with('F') && k.len() >= 2 => k[1..]
                .parse::<u8>()
                .is_ok_and(|n| matches!(&event.key, rune::Key::Function(f) if *f == n)),
            k if k.chars().count() == 1 => {
                let target = k.chars().next().unwrap_or(' ');
                if primary && event.is_command(target.to_ascii_lowercase()) {
                    return true;
                }
                match &event.key {
                    rune::Key::Command(c) => c.eq_ignore_ascii_case(&target),
                    rune::Key::Text(t) if t.chars().count() == 1 => t
                        .chars()
                        .next()
                        .is_some_and(|c| c.eq_ignore_ascii_case(&target)),
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

/// Persistent user settings saved to `<data_dir>/desktop_settings.json`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DesktopPreferences {
    pub dark: bool,
    pub theme_preset: ThemePreset,
    pub accent_hex: String,
    pub custom_bg_hex: String,
    pub custom_surface_hex: String,
    pub card_radius: f32,
    pub pairing_url_override: String,
    pub video_volume: f32,
    pub video_muted: bool,
    /// Global mute override for all videos across Viewer & Inspector previews.
    pub video_global_mute: bool,
    /// When `true` (default, VLC-style), Left/Right arrow keys seek ±5 s while watching a video;
    /// when `false`, Left/Right always navigate to Previous/Next item.
    pub video_arrow_seek: bool,
    pub video_rate: f32,
    pub video_looping: bool,
    /// Prevent destructive/write mutations across the library while enabled.
    pub read_only_mode: bool,
    /// Remembered SQLite `.db` or adopted Eagle `.library` paths for the library switcher.
    pub recent_libraries: Vec<String>,
    #[serde(deserialize_with = "crate::prefs_lenient::btree_map")]
    pub shortcuts: std::collections::BTreeMap<ShortcutAction, KeyChord>,
    pub subfolders_expanded_default: bool,
    /// Hide the subfolder browser strip/rail in mixed folder views (persisted).
    #[serde(default)]
    pub subfolders_hidden: bool,
    /// Which edge of a folder's items the subfolder panel docks on.
    pub subfolder_dock: crate::subfolder_dock::SubfolderDock,
    /// The dragged size of the expanded subfolder panel on each edge (`None`: never dragged).
    pub subfolder_sizes: crate::subfolder_dock::SubfolderSizes,
    /// The dragged height of the collapsed top/bottom subfolder band (`None`: crisp single row).
    #[serde(default)]
    pub subfolder_collapsed_sizes: crate::subfolder_dock::SubfolderSizes,
    /// Dock edge and vertical-stack placements for the shell panels (Library, Viewer, Info, AI).
    pub panel_docks: crate::panel_dock::PanelDockPrefs,
    pub sticky_multiselect: bool,
    pub viewer_wheel_mode: ViewerWheelMode,
    pub viewer_preload_radius: u8,
    pub viewer_loupe_zoom: f32,
    pub viewer_loupe_square: bool,
    pub auto_tag_general_threshold: f32,
    pub auto_tag_character_threshold: f32,
    /// The old, inactive auto_tag_on_import default was true. Use a new key
    /// so upgrades never opt an existing library into automatic scanning.
    pub wd3_review_on_import: bool,
    pub auto_tag_stage_as_suggestions: bool,
    pub llm_endpoint_url: String,
    pub llm_model: String,
    pub llm_api_key_env: String,
    pub llm_allow_direct_actions: bool,
    pub mcp_enabled: bool,
    pub mcp_port: u16,
    pub mcp_write_mode: McpWriteMode,
    pub plugin_themes: Vec<crate::plugins::PluginThemeOverride>,
    pub enabled_plugins: Vec<String>,
    pub disabled_plugins: Vec<String>,
    /// Show descendant folders' items inside an open folder (persisted `include_subfolders`).
    pub include_subfolders: bool,
    /// Grid captions (filename + `W × H`) under thumbnails.
    pub show_captions: bool,
    /// Dock Assistant beside Info instead of switching inside one right studio dock.
    pub right_studio_split: bool,
    /// Per-folder remembered sort (`FolderId` → key + direction).
    #[serde(deserialize_with = "crate::prefs_lenient::map")]
    pub folder_sort_overrides: HashMap<FolderId, SortOrder>,
    /// Visible List View columns in display order (`Name` always first).
    #[serde(deserialize_with = "crate::prefs_lenient::vec")]
    pub list_columns: Vec<ListColumn>,
    /// User-dragged List View column widths in points (missing → the column's default).
    #[serde(deserialize_with = "crate::prefs_lenient::map")]
    pub list_column_widths: HashMap<ListColumn, f32>,
    /// Register Suzaku to launch when the user signs in (`rune::login_item`).
    #[serde(default = "default_false")]
    pub start_at_boot: bool,
    /// Launch hidden in the system tray, without opening the window.
    #[serde(default = "default_false")]
    pub start_minimized: bool,
    /// Windows: the exact command of the daemon's own autostart entry (`SuzakuServer`) that
    /// Suzaku removed while Start at Boot was on, written back when it is turned off.
    #[serde(default)]
    pub daemon_autostart_removed: Option<String>,
    /// Closing the window hides Suzaku to the tray (catalog, GPU and watchers stay warm)
    /// instead of quitting. Quit from the tray menu or `Ctrl+Q`.
    #[serde(default = "default_true")]
    pub keep_running_in_background: bool,
    pub automatic_updates: bool,
    pub last_update_check: i64,
    /// Keep an adopted Eagle library in sync automatically: a quiet catch-up sync on launch, on
    /// library switch and when Read-Only Mode ends, plus the live watcher that follows Eagle's
    /// changes while Suzaku runs. Off leaves only the manual "Sync from another app".
    #[serde(default = "default_true")]
    pub eagle_auto_sync: bool,
    /// Pinned and recently used tags of the right-click Tag menu, per library (the key is the
    /// library's database path; tags are stored by name because tag ids belong to one library).
    #[serde(deserialize_with = "crate::prefs_lenient::map")]
    pub quick_tags: HashMap<String, QuickTags>,
    /// Preferences overhaul groups (`prefs_ext.rs`).
    pub sidebar: crate::prefs_ext::SidebarPrefs,
    pub controls: crate::prefs_ext::ControlPrefs,
    pub preview: crate::prefs_ext::PreviewPrefs,
    pub notifications: crate::prefs_ext::NotificationPrefs,
    pub lock: crate::prefs_ext::LockPrefs,
    pub auto_import: crate::prefs_ext::AutoImportPrefs,
    /// Scheduled & pre-AI SQLite backup policy (shared with `phoenixd`).
    pub backup: crate::prefs_ext::BackupPrefs,
    pub ai_models: crate::prefs_ext::AiModelPrefs,
    /// Autotagger plugin settings (install folder, nightly schedule).
    pub tagger: crate::prefs_ext::TaggerPrefs,
    /// Which fields the search box looks in (the dropdown beside it).
    pub search_scope: crate::filters::SearchScope,
    /// Keep the window above every other window (the pin in the title bar).
    pub always_on_top: bool,
    /// Persisted main-window opacity (`0.2..=1.0`, default `1.0`).
    #[serde(default = "default_window_opacity")]
    pub window_opacity: f32,
    /// Caption lines, extension label, thumbnail arrangement (View & Layout popover).
    pub view: crate::view_options::ViewOptions,
    /// Preferred UI language BCP-47 tag (`None` or `"system"` = follow OS locale).
    #[serde(default)]
    pub language: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

fn default_window_opacity() -> f32 {
    crate::window_pin::DEFAULT_OPACITY
}

/// Narrowest and widest a resizable List View column may be dragged, in points.
pub const LIST_COLUMN_MIN_W: f32 = 56.0;
pub const LIST_COLUMN_MAX_W: f32 = 520.0;

/// One selectable List View column. `Name` (thumbnail + filename) is pinned first and always
/// shown; the rest are toggled from the column chooser and keep their own widths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ListColumn {
    Name,
    Dimensions,
    Format,
    Size,
    Rating,
    Duration,
    DateImported,
    DateModified,
    Tags,
    Folder,
    Favorite,
    Colors,
    AspectRatio,
}

impl ListColumn {
    /// Every column, in chooser order.
    pub const ALL: [ListColumn; 13] = [
        ListColumn::Name,
        ListColumn::Dimensions,
        ListColumn::Format,
        ListColumn::Size,
        ListColumn::Rating,
        ListColumn::Duration,
        ListColumn::DateImported,
        ListColumn::DateModified,
        ListColumn::Tags,
        ListColumn::Folder,
        ListColumn::Favorite,
        ListColumn::Colors,
        ListColumn::AspectRatio,
    ];

    /// The default visible set: every column fits beside a docked inspector at 1280 pt (the
    /// Folder column, redundant inside a folder, is one click away in the chooser).
    pub const DEFAULT: [ListColumn; 6] = [
        ListColumn::Name,
        ListColumn::Dimensions,
        ListColumn::Format,
        ListColumn::Rating,
        ListColumn::Size,
        ListColumn::DateImported,
    ];

    /// Stable id used in element keys and chooser menu ids.
    pub fn id(self) -> &'static str {
        match self {
            ListColumn::Name => "name",
            ListColumn::Dimensions => "dimensions",
            ListColumn::Format => "format",
            ListColumn::Size => "size",
            ListColumn::Rating => "rating",
            ListColumn::Duration => "duration",
            ListColumn::DateImported => "date-imported",
            ListColumn::DateModified => "date-modified",
            ListColumn::Tags => "tags",
            ListColumn::Folder => "folder",
            ListColumn::Favorite => "favorite",
            ListColumn::Colors => "colors",
            ListColumn::AspectRatio => "aspect-ratio",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|column| column.id() == id)
    }

    /// Header caption.
    pub fn title(self) -> &'static str {
        match self {
            ListColumn::Name => "Name",
            ListColumn::Dimensions => "Dimensions",
            ListColumn::Format => "Format",
            ListColumn::Size => "Size",
            ListColumn::Rating => "Rating",
            ListColumn::Duration => "Duration",
            ListColumn::DateImported => "Imported",
            ListColumn::DateModified => "Modified",
            ListColumn::Tags => "Tags",
            ListColumn::Folder => "Folder",
            ListColumn::Favorite => "Favorite",
            ListColumn::Colors => "Colors",
            ListColumn::AspectRatio => "Aspect",
        }
    }

    /// Chooser menu caption (the header caption, spelled out where it is abbreviated).
    pub fn menu_title(self) -> &'static str {
        match self {
            ListColumn::DateImported => "Date Imported",
            ListColumn::DateModified => "Date Modified",
            ListColumn::AspectRatio => "Aspect Ratio",
            other => other.title(),
        }
    }

    /// Default width in points. `Name` flexes into the remaining room; this is its floor.
    pub fn default_width(self) -> f32 {
        match self {
            ListColumn::Name => 180.0,
            ListColumn::Dimensions => 96.0,
            ListColumn::Format => 60.0,
            ListColumn::Size => 72.0,
            ListColumn::Rating => 60.0,
            ListColumn::Duration => 64.0,
            ListColumn::DateImported => 88.0,
            ListColumn::DateModified => 88.0,
            ListColumn::Tags => 160.0,
            ListColumn::Folder => 132.0,
            ListColumn::Favorite => 64.0,
            ListColumn::Colors => 84.0,
            ListColumn::AspectRatio => 60.0,
        }
    }

    /// The library sort a header click applies, or `None` for a column the library cannot
    /// order by (its header reads as plain, non-clickable text).
    pub fn sort_key(self) -> Option<SortKey> {
        match self {
            ListColumn::Name => Some(SortKey::Name),
            ListColumn::Size => Some(SortKey::SizeBytes),
            ListColumn::Rating => Some(SortKey::Rating),
            ListColumn::DateImported => Some(SortKey::CreatedAt),
            ListColumn::DateModified => Some(SortKey::ModifiedAt),
            _ => None,
        }
    }

    /// Direction a first click on this header sorts in: A→Z for names, largest / newest first
    /// otherwise.
    pub fn default_sort_dir(self) -> SortDir {
        if self == ListColumn::Name {
            SortDir::Asc
        } else {
            SortDir::Desc
        }
    }
}

/// Folder-name marquee timing (sidebar, active row only): hold at the start, pan left at a
/// constant reading speed until the end is comfortably in view, hold, then glide back.
pub const FOLDER_MARQUEE_HOLD_S: f64 = 1.5;
/// Pan speed in points per second.
pub const FOLDER_MARQUEE_SPEED: f32 = 32.0;
/// Extra travel past the exact overflow so the last glyph clears the clip edge.
pub const FOLDER_MARQUEE_TAIL: f32 = 6.0;
/// Travel is rounded up to this step so nearby widths share one interned keyframe track.
pub const FOLDER_MARQUEE_STEP: f32 = 4.0;
/// Overflows below this stay static (a sub-pixel or one-glyph cut reads as crisp text).
pub const FOLDER_MARQUEE_MIN_OVERFLOW: f32 = 1.0;
/// Return glide speed multiplier relative to the pan, and its shortest duration.
const FOLDER_MARQUEE_RETURN_SPEEDUP: f32 = 3.0;
const FOLDER_MARQUEE_RETURN_MIN_S: f64 = 0.6;

/// Leftward travel in points for a label of `text_w` inside `room_w`: `0.0` when it fits.
pub fn folder_marquee_travel(text_w: f32, room_w: f32) -> f32 {
    if !text_w.is_finite() || !room_w.is_finite() || room_w <= 0.0 {
        return 0.0;
    }
    let overflow = text_w - room_w;
    if overflow < FOLDER_MARQUEE_MIN_OVERFLOW {
        return 0.0;
    }
    ((overflow + FOLDER_MARQUEE_TAIL) / FOLDER_MARQUEE_STEP).ceil() * FOLDER_MARQUEE_STEP
}

/// Phase durations `(hold, pan, hold, return)` in seconds for a `travel`-point marquee.
pub fn folder_marquee_phases(travel: f32) -> [f64; 4] {
    let pan = f64::from(travel.max(FOLDER_MARQUEE_STEP) / FOLDER_MARQUEE_SPEED);
    let back = f64::from(
        travel.max(FOLDER_MARQUEE_STEP) / (FOLDER_MARQUEE_SPEED * FOLDER_MARQUEE_RETURN_SPEEDUP),
    )
    .max(FOLDER_MARQUEE_RETURN_MIN_S);
    [FOLDER_MARQUEE_HOLD_S, pan, FOLDER_MARQUEE_HOLD_S, back]
}

/// The marquee's horizontal offset (≤ 0) at `t_s` seconds into its loop. Linear segments, the
/// same piecewise track the sidebar's keyframes play on the render clock.
#[cfg(test)]
pub fn folder_marquee_offset(travel: f32, t_s: f64) -> f32 {
    if travel <= 0.0 || !t_s.is_finite() {
        return 0.0;
    }
    let [hold, pan, hold_end, back] = folder_marquee_phases(travel);
    let period = hold + pan + hold_end + back;
    let t = t_s.rem_euclid(period);
    let progress = if t < hold {
        0.0
    } else if t < hold + pan {
        (t - hold) / pan
    } else if t < hold + pan + hold_end {
        1.0
    } else {
        1.0 - (t - hold - pan - hold_end) / back
    };
    -(travel * progress.clamp(0.0, 1.0) as f32)
}

/// A grid sort choice (key + direction) remembered per folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SortOrder {
    pub key: SortKey,
    pub dir: SortDir,
}

impl Default for DesktopPreferences {
    fn default() -> Self {
        Self {
            dark: true,
            theme_preset: ThemePreset::ObsidianStudio,
            accent_hex: String::new(),
            custom_bg_hex: String::new(),
            custom_surface_hex: String::new(),
            card_radius: 8.0,
            pairing_url_override: String::new(),
            video_volume: 1.0,
            video_muted: false,
            video_global_mute: false,
            video_arrow_seek: true,
            video_rate: 1.0,
            video_looping: true,
            read_only_mode: false,
            recent_libraries: Vec::new(),
            shortcuts: std::collections::BTreeMap::new(),
            subfolders_expanded_default: true,
            subfolders_hidden: false,
            subfolder_dock: Default::default(),
            subfolder_sizes: Default::default(),
            subfolder_collapsed_sizes: Default::default(),
            panel_docks: Default::default(),
            sticky_multiselect: true,
            viewer_wheel_mode: ViewerWheelMode::Zoom,
            viewer_preload_radius: 3,
            viewer_loupe_zoom: 2.5,
            viewer_loupe_square: false,
            auto_tag_general_threshold: 0.35,
            auto_tag_character_threshold: 0.85,
            wd3_review_on_import: false,
            auto_tag_stage_as_suggestions: true,
            llm_endpoint_url: "http://127.0.0.1:11434/v1".to_string(),
            llm_model: "qwen3:8b".to_string(),
            llm_api_key_env: "OPENAI_API_KEY".to_string(),
            llm_allow_direct_actions: true,
            mcp_enabled: true,
            mcp_port: 47120,
            mcp_write_mode: McpWriteMode::DirectControl,
            plugin_themes: Vec::new(),
            enabled_plugins: Vec::new(),
            disabled_plugins: Vec::new(),
            include_subfolders: true,
            show_captions: true,
            right_studio_split: true,
            folder_sort_overrides: HashMap::new(),
            list_columns: ListColumn::DEFAULT.to_vec(),
            list_column_widths: HashMap::new(),
            start_at_boot: false,
            start_minimized: false,
            daemon_autostart_removed: None,
            keep_running_in_background: true,
            automatic_updates: crate::updates::default_enabled(),
            last_update_check: 0,
            eagle_auto_sync: true,
            quick_tags: HashMap::new(),
            sidebar: Default::default(),
            controls: Default::default(),
            preview: Default::default(),
            notifications: Default::default(),
            lock: Default::default(),
            auto_import: Default::default(),
            backup: Default::default(),
            ai_models: Default::default(),
            tagger: Default::default(),
            search_scope: crate::filters::SearchScope::default(),
            always_on_top: false,
            window_opacity: crate::window_pin::DEFAULT_OPACITY,
            view: crate::view_options::ViewOptions::default(),
            language: None,
        }
    }
}

/// One writer of the settings file at a time (the UI thread and the login-item worker).
static SETTINGS_WRITE_LOCK: Mutex<()> = Mutex::new(());
/// The removed daemon autostart command a worker persisted; saves from a UI copy that does not
/// know it yet keep it in the file.
static PERSISTED_DAEMON_AUTOSTART: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

impl DesktopPreferences {
    pub fn settings_path() -> Option<PathBuf> {
        #[cfg(test)]
        {
            None
        }
        #[cfg(not(test))]
        {
            LiveLibrary::user_dir().map(|dir| dir.join(phoenix_db::layout::DESKTOP_SETTINGS_FILE))
        }
    }

    pub fn load() -> Self {
        let Some(path) = Self::settings_path() else {
            return Self::default();
        };
        Self::load_from(&path)
    }

    /// Reads settings from `path`. Fields this build cannot parse keep their defaults without
    /// resetting the rest (see `prefs_lenient`); a file that is not JSON at all gives the
    /// defaults. Either way the original is copied to `<file>.bak` before it can be saved over.
    /// Older-version migrations ([`Self::migrate_legacy`]) are applied on top.
    pub fn load_from(path: &std::path::Path) -> Self {
        let (prefs, notes) = Self::load_with_notes(path);
        if !notes.is_empty() {
            crate::prefs_lenient::set_notice(notes.join(" "));
        }
        prefs
    }

    /// [`Self::load_from`] without the global notice: what went wrong, for the caller to show.
    /// Also blocks later saves of `path` whenever the file must not be overwritten.
    pub(crate) fn load_with_notes(path: &std::path::Path) -> (Self, Vec<String>) {
        use crate::prefs_lenient as lenient;
        let mut notes: Vec<String> = Vec::new();
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return (Self::default(), notes);
            }
            Err(err) => {
                // The file is there but cannot be read (locked, permissions, a device error).
                // Defaults are NOT something to persist over it: keep a copy if we can, and
                // refuse every save this session so the password lock and settings survive.
                let kept = lenient::back_up(path);
                lenient::block_saves(path, false);
                notes.push(format!(
                    "Settings file could not be read ({err}): started with defaults and changes \
                     will not be saved this session so the file is not overwritten.{}",
                    kept.map(|p| format!(" A copy is at {}.", p.display()))
                        .unwrap_or_default()
                ));
                return (Self::default(), notes);
            }
        };
        let (raw, lossy) = lenient::decode_text(&bytes);
        let (prefs, needs_backup) = match lenient::parse::<Self>(&raw) {
            Some((mut prefs, dropped)) => {
                let v2_dropped = Self::merge_shortcuts_v2(&mut prefs, &raw);
                (prefs, dropped || lossy || v2_dropped)
            }
            None => (Self::default(), true),
        };
        let lock_lost = prefs.lock.password_hash.is_none() && Self::file_had_a_lock(&raw);
        let mut kept = None;
        if needs_backup || lock_lost {
            kept = lenient::back_up(path);
            if kept.is_none() {
                lenient::block_saves(path, false);
                notes.push(
                    "Settings file could not be fully read and could not be backed up: changes \
                     will not be saved this session so the file is not overwritten."
                        .to_string(),
                );
            }
        }
        if lock_lost {
            // Saving defaults now would erase the only copy of the lock from the live file.
            lenient::block_saves(path, true);
            notes.push(format!(
                "The settings file had a password lock that could not be read, so it was not \
                 applied.{} Changes are not saved until you set a new password here.",
                kept.map(|p| format!(" The original file was kept as {}.", p.display()))
                    .unwrap_or_default()
            ));
        }
        (Self::migrate_legacy(prefs, &raw), notes)
    }

    /// Whether the settings text names a password hash (readable or not).
    fn file_had_a_lock(raw: &str) -> bool {
        match serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) {
            Ok(value) => value
                .get("lock")
                .and_then(|lock| lock.get("password_hash"))
                .is_some_and(|hash| !hash.is_null()),
            // Not JSON at all (torn write): look for the hash text itself.
            Err(_) => raw.contains("password_hash") && raw.contains("$argon2"),
        }
    }

    /// Shortcuts for actions older builds do not know are stored under `shortcuts_v2` (see
    /// [`Self::to_file_json`]); fold them back into [`Self::shortcuts`].
    fn merge_shortcuts_v2(prefs: &mut Self, raw: &str) -> bool {
        let Ok(value) =
            serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
        else {
            return false;
        };
        let Some(entries) = value.get("shortcuts_v2").and_then(|v| v.as_object()) else {
            return false;
        };
        let mut dropped = false;
        for (key, chord) in entries {
            let action =
                serde_json::from_value::<ShortcutAction>(serde_json::Value::String(key.clone()));
            let chord = serde_json::from_value::<KeyChord>(chord.clone());
            match (action, chord) {
                (Ok(action), Ok(chord)) => {
                    prefs.shortcuts.insert(action, chord);
                }
                // An action only a newer build knows: kept in a backup, not silently lost.
                _ => dropped = true,
            }
        }
        dropped
    }

    /// The settings file's JSON. Older builds parse every enum they know *strictly*, and one
    /// unknown `ShortcutAction` key resets the whole file (the password hash included), so
    /// `shortcuts` only carries actions those builds have; bindings for newer actions go to
    /// `shortcuts_v2`, a field they ignore.
    pub fn to_file_json(&self) -> Option<String> {
        let mut value = serde_json::to_value(self).ok()?;
        let object = value.as_object_mut()?;
        let (mut legacy, mut newer) = (serde_json::Map::new(), serde_json::Map::new());
        for (action, chord) in &self.shortcuts {
            let key = serde_json::to_value(action).ok()?.as_str()?.to_string();
            let chord = serde_json::to_value(chord).ok()?;
            if action.known_to_older_builds() {
                legacy.insert(key, chord);
            } else {
                newer.insert(key, chord);
            }
        }
        object.insert("shortcuts".to_string(), legacy.into());
        if !newer.is_empty() {
            object.insert("shortcuts_v2".to_string(), newer.into());
        }
        serde_json::to_string_pretty(&value).ok()
    }

    /// Parses a settings file and migrates what older versions wrote. Before the View & Layout
    /// popover got its own "Item info" switch, `show_captions: false` hid the whole caption, so a
    /// file without `view.show_item_info` and with captions off keeps the info line off too
    /// (otherwise an upgrade would bring the second caption line back).
    pub fn from_json(raw: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        let has_info_switch = value
            .get("view")
            .and_then(|view| view.get("show_item_info"))
            .is_some();
        let mut prefs: Self = serde_json::from_value(value).ok()?;
        let _ = Self::merge_shortcuts_v2(&mut prefs, raw);
        if !has_info_switch && !prefs.show_captions {
            prefs.view.show_item_info = false;
        }
        Some(prefs)
    }

    /// Applies [`Self::from_json`]'s older-version migrations to preferences that were parsed
    /// leniently from `raw`.
    fn migrate_legacy(mut prefs: Self, raw: &str) -> Self {
        let has_info_switch = serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|v| {
                v.get("view")
                    .map(|view| view.get("show_item_info").is_some())
            })
            .unwrap_or(false);
        if !has_info_switch && !prefs.show_captions {
            prefs.view.show_item_info = false;
        }
        prefs
    }

    pub fn save(&self) -> bool {
        let Some(path) = Self::settings_path() else {
            return true;
        };
        self.save_to(&path)
    }

    /// Writes the settings file when there is none yet. The daemon refuses every MCP call while
    /// the file is missing (it fails closed), so a first launch writes the defaults this window
    /// shows in Settings → MCP & Sync.
    pub fn save_if_missing(&self) -> bool {
        match Self::settings_path() {
            Some(path) => self.save_to_if_missing(&path),
            None => false,
        }
    }

    /// [`Self::save_if_missing`] for `path`: `true` when this call created the file. The check
    /// runs under the settings write lock, so it never races another save.
    pub fn save_to_if_missing(&self, path: &std::path::Path) -> bool {
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !path.exists() && self.write_settings_locked(path)
    }

    /// Writes the settings to `path` unless loading that file went wrong this session
    /// (unreadable, not backed up): then the file stays exactly as it is.
    /// `true` when the file now holds these settings; `false` when the save was refused or
    /// the write failed.
    pub fn save_to(&self, path: &std::path::Path) -> bool {
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.write_settings_locked(path)
    }

    /// The write itself; the caller holds [`SETTINGS_WRITE_LOCK`]. A removed-daemon-autostart
    /// command that a worker persisted is never dropped by a save from a copy that predates it.
    fn write_settings_locked(&self, path: &std::path::Path) -> bool {
        if crate::prefs_lenient::saves_blocked(path) {
            return false;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let pending = PERSISTED_DAEMON_AUTOSTART.lock().ok().and_then(|slots| {
            slots
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, command)| command.clone())
        });
        // The worker's command is newer than this copy's: absent here it is added, different
        // here (a one-entry form that predates a two-entry one) the two are merged.
        let owed = match (pending, self.daemon_autostart_removed.as_deref()) {
            (Some(persisted), None) => Some(persisted),
            (Some(persisted), Some(own)) if own != persisted => {
                Some(crate::tray_app::merge_remembered(own, &persisted))
            }
            _ => None,
        };
        let json = match owed {
            Some(command) => {
                let mut copy = self.clone();
                copy.daemon_autostart_removed = Some(command);
                copy.to_file_json()
            }
            None => self.to_file_json(),
        };
        let Some(json) = json else {
            return false;
        };
        // A uniquely named temp file per write (two writers never share one), fsynced before
        // the rename and the directory after it: a crash cannot leave a torn file that would
        // drop the password lock.
        phoenix_core::atomic_fs::write(
            path,
            json.as_bytes(),
            phoenix_core::atomic_fs::WriteOptions::DURABLE,
        )
        .is_ok()
    }

    /// Called by the discovery worker. Merge into the newest settings so a
    /// late scan cannot revert edits, lock settings, or a plugin disable.
    #[cfg(not(test))]
    pub(crate) fn update_plugin_themes(update: impl FnOnce(&mut Self)) {
        let Some(path) = Self::settings_path() else {
            return;
        };
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !path.is_file() {
            return;
        }
        let (mut prefs, notes) = Self::load_with_notes(&path);
        if !notes.is_empty() {
            return;
        }
        let previous = prefs.plugin_themes.clone();
        update(&mut prefs);
        if previous != prefs.plugin_themes {
            prefs.write_settings_locked(&path);
        }
    }

    /// Stores the removed daemon autostart command in the settings file at `path`
    /// (read–modify–write under the one write lock, so a save from the UI thread cannot
    /// interleave) and reads it back; `true` only when it is really there. The command is also
    /// kept for every later save of this process, whose in-memory copy may predate it.
    pub fn persist_daemon_autostart_removed_at(path: &std::path::Path, saved: &str) -> bool {
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (mut prefs, _notes) = Self::load_with_notes(path);
        if prefs.daemon_autostart_removed.as_deref() != Some(saved) {
            prefs.daemon_autostart_removed = Some(saved.to_string());
            if !prefs.write_settings_locked(path) {
                return false;
            }
        }
        if let Ok(mut slots) = PERSISTED_DAEMON_AUTOSTART.lock() {
            slots.retain(|(p, _)| p != path);
            slots.push((path.to_path_buf(), saved.to_string()));
        }
        Self::load_with_notes(path)
            .0
            .daemon_autostart_removed
            .as_deref()
            == Some(saved)
    }

    /// The removed command was written back: saves no longer carry it.
    pub fn forget_persisted_daemon_autostart(path: &std::path::Path) {
        if let Ok(mut slots) = PERSISTED_DAEMON_AUTOSTART.lock() {
            slots.retain(|(p, _)| p != path);
        }
    }

    /// [`Self::persist_daemon_autostart_removed_at`] on the real settings file.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn persist_daemon_autostart_removed(saved: &str) -> bool {
        Self::settings_path()
            .is_some_and(|path| Self::persist_daemon_autostart_removed_at(&path, saved))
    }
}

/// First-paint batch size for live interactive SQLite fallback queries (64 items = ~2 chunks,
/// 8× faster than 512 on cold external USB HDDs).
const LIVE_FIRST_PAINT_ITEMS: usize = 64;

/// The first-paint stage of a query on the worker thread.
fn query_lib_first(
    lib: &LiveLibrary,
    query: &LiveQuery,
    cancel: &QueryCancel,
) -> Result<LiveQueryPage, String> {
    lib.query_first_page(query, LIVE_FIRST_PAINT_ITEMS, Some(cancel))
        .map_err(|e| e.to_string())
}

impl std::fmt::Debug for DesktopState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopState")
            .field("dark", &self.dark)
            .field("active_view", &self.active_view)
            .field("active_folder", &self.active_folder)
            .field("folders_len", &self.folders.len())
            .field("items_len", &self.store.len())
            .field("selected_item", &self.selected_item)
            .field("inspector_open", &self.inspector_open)
            .field("viewer_open", &self.viewer_open)
            .field("viewer_fullscreen", &self.viewer_fullscreen)
            .field("layout_mode", &self.layout_mode)
            .field("library_name", &self.library_name)
            .field("total_items", &self.total_items)
            .finish_non_exhaustive()
    }
}

impl Default for DesktopState {
    fn default() -> Self {
        Self {
            dark: true,
            active_view: ActiveView::SetsGrid,
            active_folder: None,
            folders: Vec::new(),
            sidebar_expanded: HashSet::new(),
            sidebar_jump: String::new(),
            folder_tree_revision: 0,
            folder_data_revision: 0,
            folder_index: RefCell::new(FolderIndex::default()),
            last_decode_epoch: 0,
            last_grayscale_epoch: 0,
            last_detached_grayscale_epoch: 0,
            last_font_preview_epoch: 0,
            last_detached_font_preview_epoch: 0,
            last_model3d_preview_epoch: 0,
            last_detached_model3d_preview_epoch: 0,
            last_bookmark_preview_epoch: 0,
            last_detached_bookmark_preview_epoch: 0,
            last_funscript_preview_epoch: 0,
            last_detached_funscript_preview_epoch: 0,
            aux_inbox: Arc::new(Mutex::new(Vec::new())),
            pasted_sources: std::collections::HashMap::new(),
            query_worker: CoalescingWorker::new("suzaku-query"),
            detail_worker: CoalescingWorker::new("suzaku-detail"),
            viewer_path_workers: std::array::from_fn(|_| {
                CoalescingWorker::new("suzaku-viewer-path")
            }),
            viewer_path_requests: Default::default(),
            copy_image_worker: CoalescingWorker::new("suzaku-copy-image"),
            copy_image_generation: 0,
            copy_image_inbox: Arc::new(Mutex::new(None)),
            counts_worker: CoalescingWorker::new("suzaku-counts"),
            tag_counts_worker: CoalescingWorker::new("suzaku-tag-counts"),
            smart_counts_worker: CoalescingWorker::new("suzaku-smart-counts"),
            smart_folder_counts: HashMap::new(),
            smart_counts_key: None,
            smart_counts_started: None,
            tree_worker: CoalescingWorker::new("suzaku-tree"),
            tag_catalog_worker: CoalescingWorker::new("suzaku-tag-catalog"),
            tree_generation: 0,
            tag_catalog_generation: 0,
            counts_generation: 0,
            duplicates_generation: 0,
            lock_epoch: 0,
            smart_folders_rev: 0,
            tree_pending_counts: HashMap::new(),
            duplicates_worker: CoalescingWorker::new("suzaku-dups"),
            board_worker: CoalescingWorker::new("suzaku-board-hydrate"),
            board_meta_generation: Arc::new(AtomicU64::new(0)),
            board_hydration_req: Arc::new(AtomicU64::new(0)),
            originals_worker: CoalescingWorker::new("suzaku-originals"),
            export_cancel: Arc::new(AtomicBool::new(false)),
            tags_worker: CoalescingWorker::new("suzaku-tags"),
            multi_tags_worker: CoalescingWorker::new("suzaku-multi-tags"),
            multi_tags_inbox: Arc::new(Mutex::new(None)),
            multi_meta_worker: CoalescingWorker::new("suzaku-multi-meta"),
            multi_meta_generation: Arc::new(AtomicU64::new(0)),
            multi_meta_cache: RefCell::new(None),
            multi_meta_pending: Cell::new(None),
            prewarm_worker: CoalescingWorker::new("suzaku-prewarm"),
            prewarm: Arc::new(Mutex::new(PrewarmShared::default())),
            covers_worker: CoalescingWorker::new("suzaku-covers"),
            reorder_worker: SerialWorker::new("suzaku-reorder"),
            covers_generation: Arc::new(AtomicU64::new(0)),
            detail_generation: Arc::new(AtomicU64::new(0)),
            viewer_path_generation: Arc::new(AtomicU64::new(0)),
            tags_browser_rev: 0,
            tags_browser_cache: None,
            tags_browser_loading: false,
            duplicates_loading: false,
            duplicates_mode: DuplicateMode::default(),
            duplicates_unhashed: 0,
            covers_pending: HashSet::new(),
            covers_empty: HashSet::new(),
            store: ItemStore::default(),
            demo_trash: HashMap::new(),
            selected_item: None,
            selected_item_detail: None,
            multi_selection: HashSet::new(),
            filter: Filter::default(),
            sort_key: SortKey::default(),
            sort_dir: SortDir::default(),
            grid_columns: 4,
            grid_columns_manual: false,
            cover_columns: Cell::new(None),
            justified_visible_cols: Cell::new(None),
            sidebar_top_content_h: Cell::new(0.0),
            sidebar_top_viewport_h: Cell::new(0.0),
            scope_worker: CoalescingWorker::new("suzaku-folder-unseen"),
            scope_summary: None,
            scope_request: None,
            scope_retry: None,
            viewport: GridViewport {
                total_items: 0,
                columns: 4,
                row_height: 260.0,
                viewport_height: 820.0,
                first_row: 0,
                sub_row_offset: 0.0,
            },
            filter_popover_open: false,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_edit: TextEdit::default(),
            quick_switcher: crate::quick_switcher::QuickSwitcher::default(),
            inspector_open: true,
            viewer_open: false,
            viewer_opened_by_pointer: false,
            viewer_tap: crate::tap_debounce::TapDebounce::default(),
            folder_pointer_press_s: f64::NEG_INFINITY,
            tag_popup: crate::tag_suggest::TagFieldPopup::default(),
            pending_random_image: None,
            viewer_zoom: 1.0,
            viewer_pan: (0.0, 0.0),
            viewer_font_sample_edit: TextEdit::default(),
            viewer_model3d_azimuth: phoenix_media::model3d::CameraView::iso().azimuth_deg,
            viewer_model3d_elevation: phoenix_media::model3d::CameraView::iso().elevation_deg,
            viewer_model3d_wireframe: false,
            assistant_open: false,
            assistant_input: String::new(),
            assistant_edit: TextEdit::default(),
            assistant_messages: Vec::new(),
            applied_history: Vec::new(),
            search_query: String::new(),
            total_items: 0,
            status_toast: None,
            status_toast_filter: None,
            status_toast_seen: None,
            status_toast_at_s: None,
            status_toast_undoable: None,
            status_toast_recorded: 0,
            toast_undo: None,
            toast_undo_marks: 0,
            toast_reveal_path: None,
            library_switcher_open: false,
            zoom_slider_dragging: false,
            zoom_badge_until_s: None,
            plugin_install_url: String::new(),
            plugin_install_edit: TextEdit::new(""),
            funscript_ui: crate::funscript::ui::FunscriptUi::default(),
            library_job: None,
            snapshot_job: None,
            backup: crate::backup_ui::BackupRuntime::default(),
            eagle_sync_job: None,
            eagle_sync_auto: false,
            eagle_sync_cancel: Arc::new(AtomicBool::new(false)),
            eagle_sync_handle: None,
            eagle_watcher_enabled: false,
            eagle_watcher: None,
            eagle_watch_inbox: Arc::new(Mutex::new(Vec::new())),
            login_item_job: None,
            login_item_status_note: None,
            plugin_install_job: None,
            plugin_store_ui: crate::plugin_store_ui::PluginStoreUiState::default(),
            plugin_folder_job: None,
            plugin_starting: false,
            plugin_scan: None,
            sidebar_collapsed: false,
            sidebar_smart_folders_collapsed: false,
            sidebar_tag_groups_collapsed: false,
            sidebar_pinned_collapsed: false,
            sidebar_folders_collapsed: false,
            thumb_scale: 0.75,
            hovered_set: None,
            hovered_suggested_tag: None,
            hovered_rating_star: None,
            recent_count: 0,
            unsorted_count: 0,
            favourites_count: 0,
            tagging_status: None,
            library_open_error: None,
            library_preparing: None,
            library_open_job: None,
            folder_meta: HashMap::new(),
            item_media_paths: HashMap::new(),
            tag_catalog: HashMap::new(),
            tag_groups: Vec::new(),
            tag_group_members: HashMap::new(),
            tag_parents: HashMap::new(),
            tag_recursive_counts: HashMap::new(),
            tag_counts_rev: 0,
            tag_counts_generation: 0,
            tag_tree_rev: 0,
            sidebar_tags_collapsed: false,
            sidebar_tags_expanded: HashSet::new(),
            tag_drop_hover: None,
            tag_drop_root_hover: false,
            collapsed_tag_groups: HashSet::new(),
            active_tag_group: None,
            inspector_extra: None,
            inspector_ocr_collapsed: false,
            inspector_ocr_expanded_item: None,
            ocr_running_item: None,
            #[cfg(test)]
            ocr_status_override: None,
            live_library: None,
            library_name: "Suzaku".to_string(),
            waker: None,
            query_generation: Arc::new(AtomicU64::new(0)),
            query_inbox: Arc::new(Mutex::new(Vec::new())),
            last_query: None,
            first_page_len: 0,
            scrub: ScrubHub::default(),
            last_scrub_epoch: 0,
            folder_scrub: FolderScrubHub::default(),
            last_folder_scrub_epoch: 0,
            layout_cache: RefCell::new(LayoutCache::default()),
            scroll_geom: RefCell::new(None),
            viewer_paths: RefCell::new(HashMap::new()),
            pending_scroll: Cell::new(None),
            loading_query: false,
            layout_mode: LayoutMode::Justified,
            orientation_filter: None,
            filter_bar_open: true,
            untagged_only: false,
            unsorted_only: false,
            trash_view: false,
            tags_browser_open: false,
            untagged_count: 0,
            trash_count: 0,
            trash_plan: None,
            trash_plan_error: None,
            trash_emptying: false,
            search_edit: TextEdit::default(),
            sidebar_filter_query: String::new(),
            sidebar_filter_edit: TextEdit::default(),
            inspector_tag_input: String::new(),
            inspector_tag_edit: TextEdit::default(),
            inspector_note_input: String::new(),
            inspector_note_edit: TextEdit::default(),
            inspector_url_input: String::new(),
            inspector_url_edit: TextEdit::default(),
            inspector_name_input: String::new(),
            inspector_name_edit: TextEdit::default(),
            inspector_editing_name: false,
            viewer_fullscreen: false,
            viewer_chrome_hidden: false,
            click_through: false,
            opacity_slider_dirty: false,
            item_edits: HashMap::new(),
            viewer_edit: crate::viewer::edit::ViewerEditState::default(),
            comments: crate::comments_ui::CommentsUi::default(),
            viewer_slideshow: false,
            viewer_slideshow_last_s: 0.0,
            viewer_slideshow_interval_s: 3.0,
            viewer_slideshow_loop: true,
            viewer_slideshow_shuffle: false,
            viewer_slideshow_auto_hide: false,
            viewer_slideshow_menu_open: false,
            viewer_inspector_open: false,
            viewer_compare_item: None,
            sidebar_width: 240.0,
            inspector_width: crate::inspector::PANEL_WIDTH,
            assistant_width: 320.0,
            filter_popover_anchor: None,
            subfolders_expanded: true,
            subfolders_hidden: false,
            folder_view_height: 0.0,
            subfolder_panel_extent: 0.0,
            subfolder_drag_origin: None,
            subfolder_drag_expanded_origin: true,
            subfolder_drag_changed: false,
            side_dock_reserved: Cell::new(0.0),
            assistant_threads: vec![AssistantThread {
                id: "thread-1".to_string(),
                title: "New Chat".to_string(),
                messages: Vec::new(),
                applied_history: Vec::new(),
            }],
            active_assistant_thread: 0,
            assistant_threads_open: false,
            assistant_editing_index: None,
            assistant_renaming_thread: false,
            assistant_confirm: None,
            assistant_confirm_armed_at: None,
            assistant_deleted_thread: None,
            assistant_rename_input: String::new(),
            assistant_rename_edit: TextEdit::default(),
            smart_folders: default_smart_folders(),
            smart_folder_notes: HashMap::new(),
            smart_folder_skipped: Vec::new(),
            smart_folders_known: HashMap::new(),
            announce_smart_folder_import: None,
            dialog_smart_folder: None,
            active_smart_folder: None,
            include_subfolders: true,
            show_captions: true,
            folder_filter_query: String::new(),
            folder_filter_edit: TextEdit::default(),
            active_color_filter: None,
            extra: crate::filters::ExtraQuery::default(),
            filter_ui: crate::filter_ui::FilterUi::new(),
            image_search_token: 0,
            semantic_query_generation: 0,
            semantic_query_text: String::new(),
            semantic_busy: false,
            semantic_note: None,
            siglip2_clear_confirm: false,
            annotations: Arc::default(),
            duplicate_groups: Vec::new(),
            smart_folder_editor_open: false,
            smart_folder_editing_id: None,
            smart_folder_clear_confirm: false,
            smart_folder_draft: SmartFolderPreset::new("", ""),
            smart_folder_draft_name: String::new(),
            smart_folder_draft_edit: TextEdit::default(),
            smart_folder_tag_input: String::new(),
            smart_folder_tag_edit: TextEdit::default(),
            smart_folder_exclude_tag_input: String::new(),
            smart_folder_exclude_tag_edit: TextEdit::default(),
            smart_folder_ext_input: String::new(),
            smart_folder_ext_edit: TextEdit::default(),
            smart_folder_query_edit: TextEdit::default(),
            smart_folder_note_edit: TextEdit::default(),
            smart_folder_url_edit: TextEdit::default(),
            smart_folder_exif_edits: crate::filters::ExifFilterEdits::default(),
            unlocked_folders: HashMap::new(),
            folder_unlock_input: String::new(),
            folder_unlock_edit: TextEdit::default(),
            folder_unlock_error: None,
            folder_unlock_busy: false,
            folder_unlock_job: Arc::new(Mutex::new(None)),
            batch_note_input: String::new(),
            batch_note_edit: TextEdit::default(),
            batch_url_input: String::new(),
            batch_url_edit: TextEdit::default(),
            batch_folder_input: String::new(),
            batch_folder_edit: TextEdit::default(),
            batch_edits_selection: None,
            pairing_modal_open: false,
            pairing_uri: None,
            pairing_urls: Vec::new(),
            pairing_custom_url: String::new(),
            pairing_url_edit: TextEdit::default(),
            pairing_lan_enabled: false,
            pairing_daemon_reachable: false,
            pairing_busy: false,
            pairing_error: None,
            paired_devices: Vec::new(),
            paired_devices_loading: false,
            paired_devices_error: None,
            paired_device_confirm_revoke: None,
            paired_device_revoking: None,
            paired_devices_gen: 0,
            server_status_due: None,
            server_status_in_flight: false,
            server_status_gen: 0,
            server_status_startup_retries: 0,
            progress_banner: None,
            progress_cancellable: false,
            folder_context_target: None,
            active_subfolders: Vec::new(),
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            undo: UndoStack::default(),
            fresh_inverse: None,
            dialog: None,
            eagle_writeback: crate::eagle_writeback::EagleWriteback::default(),
            storage_view_override: None,
            dialog_edit: TextEdit::default(),
            dialog_text: String::new(),
            image_export: None,
            batch_rename: Default::default(),
            originals: Default::default(),
            dialog_pick: 0,
            dialog_color: None,
            task_busy: false,
            drop_hover: false,
            prefs: DesktopPreferences::default(),
            updates: Default::default(),
            settings_open: false,
            settings_tab: SettingsTab::General,
            settings_language_open: false,
            settings_filter_edit: TextEdit::default(),
            settings_accent_hex_edit: TextEdit::default(),
            settings_bg_hex_edit: TextEdit::default(),
            settings_surface_hex_edit: TextEdit::default(),
            capturing_shortcut: None,
            viewer_pane_open: false,
            viewer_pane_width: 380.0,
            viewer_detached: false,
            detached_viewer_fullscreen: false,
            detached_viewer_handle: None,
            viewer_video_hovering: false,
            search_focused: false,
            search_autocomplete_open: false,
            search_ac_hovered: false,
            search_ac_navigated: false,
            search_ac_index: 0,
            search_ac_cache: Vec::new(),
            search_ac_cache_key: (String::new(), 0, 0),
            sticky_multiselect_armed: false,
            palette_selected: 0,
            crumb_popover_open: false,
            viewer_loupe_active: false,
            viewer_loupe_hovering: false,
            viewer_loupe_pos: (0.0, 0.0),
            histogram_channel: HistogramChannel::Combined,
            hovered_island_star: None,
            island_tag_popover_open: false,
            island_tag_edit: TextEdit::default(),
            right_studio_tab: RightStudioTab::Info,
            right_studio_split: true,
            plugin_config_expanded: None,
            mcp_tool_count: None,
            mcp_status_probed: false,
            viewer_clock_s: 0.0,
            last_viewer_pointer_move_s: 0.0,
            sort_owner_folder: None,
            base_sort: None,
            folder_description_edit: TextEdit::default(),
            folder_description_target: None,
            plugin_toolbar_menu_open: false,
            runner_popover_open: false,
            runner_panel: None,
            tagger_panel: Default::default(),
            runner_log_open: false,
            runner_elapsed: None,
            auto_import: Default::default(),
            auto_filing: Default::default(),
            lock: Default::default(),
            ai_form: Default::default(),
            ai_import_slot: Default::default(),
            ai_rt: Default::default(),
            ai_ui: Default::default(),
            assistant_rt: Default::default(),
            app_menu: Default::default(),
            popup: None,
            detached_popup: None,
            filmstrip_revealed: None,
            detached_filmstrip_revealed: None,
            actions: crate::actions::ActionsState::default(),
            folder_drop_hover: None,
            tile_drop_hover: None,
            tag_review: None,
            pending_tag_review: Vec::new(),
            overlay_seen: 0,
            board: crate::board::BoardUiState::default(),
        }
    }
}

/// The built-in presets, defined once in `phoenix_eagle::smart_folders` so the first Eagle
/// import into a library (CLI or sync) keeps them in the list it saves.
fn default_smart_folders() -> Vec<SmartFolderPreset> {
    phoenix_eagle::smart_folders::default_presets()
        .iter()
        .filter_map(SmartFolderPreset::from_json)
        .collect()
}

impl DesktopState {
    /// Replaces the whole selection with a single item (click / Enter) and keeps the
    /// Inspector detail synchronized so clicking any item immediately populates the Info panel.
    pub fn select_single(&mut self, id: ItemId) {
        if self.selected_item != Some(id) {
            self.hovered_rating_star = None;
            self.viewer_tap = Default::default();
            if self.any_viewer_open() {
                crate::viewer::reset_zoom(self);
            }
        }
        self.sticky_multiselect_armed = false;
        self.multi_selection.clear();
        self.multi_selection.insert(id);
        self.selected_item = Some(id);
        self.sync_selected_detail();
        self.enqueue_siglip2_viewport_and_folder();
    }

    /// Adds or removes `id` from the multi-selection (Ctrl/Cmd+click, Space).
    /// When the previously-primary item is removed, the smallest remaining id
    /// becomes the new primary anchor so the detail/inspector keeps a target.
    pub fn toggle_select(&mut self, id: ItemId) {
        if !self.multi_selection.remove(&id) {
            self.multi_selection.insert(id);
            self.selected_item = Some(id);
            self.sync_selected_detail();
            return;
        }
        if self.selected_item == Some(id) {
            self.selected_item = self.multi_selection.iter().copied().min();
        }
        self.sync_selected_detail();
        self.enqueue_siglip2_viewport_and_folder();
    }

    /// Multi-selects every item between `from` and `to` inclusive (Shift+click / Shift+arrows).
    /// The endpoints are resolved against the snapshot, so the range works across chunks that
    /// are not hydrated (and across a 1.5 M-item list); when an endpoint is not in the list the
    /// range degrades to a single selection of the other endpoint.
    pub fn select_range(&mut self, from: ItemId, to: ItemId) {
        let Some(from_idx) = self.store.index_of(from) else {
            self.select_single(to);
            return;
        };
        let Some(to_idx) = self.store.index_of(to) else {
            self.select_single(from);
            return;
        };
        let (lo, hi) = if from_idx <= to_idx {
            (from_idx, to_idx)
        } else {
            (to_idx, from_idx)
        };
        self.multi_selection = self.store.ids_in(lo, hi).collect();
        self.selected_item = Some(to);
        self.sync_selected_detail();
        self.enqueue_siglip2_viewport_and_folder();
    }

    /// Selects every item of the current list (Ctrl+A) straight from the snapshot: no chunk
    /// needs to be hydrated.
    pub fn select_all_items(&mut self) {
        if self.store.is_empty() {
            return;
        }
        // Never arm sticky multiselect on Ctrl+A so a subsequent plain click selects 1 item safely.
        self.sticky_multiselect_armed = false;
        self.multi_selection = self.store.ids_in(0, usize::MAX - 1).collect();
        if self.selected_item.is_none() {
            self.selected_item = self.store.first_id();
        }
        self.sync_selected_detail();
        self.enqueue_siglip2_viewport_and_folder();
    }

    /// Replaces the item list with `items`, all resident (demo libraries and unit tests).
    pub fn set_window_items(&mut self, items: Vec<ItemSummary>) {
        self.store = ItemStore::from_items(items);
        self.viewport.total_items = self.store.len() as u32;
    }

    /// Appends `item` to the (fully resident) list; test and demo helper.
    #[cfg(test)]
    pub fn push_window_item(&mut self, item: ItemSummary) {
        let mut items: Vec<ItemSummary> = self.store.resident().cloned().collect();
        items.push(item);
        self.set_window_items(items);
    }

    /// Number of items in the active list.
    pub fn item_count(&self) -> usize {
        self.store.len()
    }

    /// Items matching the active live query (the snapshot length). While only the first-paint
    /// page of a query is in, this is the page length (see [`Self::matching_is_partial`]).
    pub fn matching_items(&self) -> u32 {
        u32::try_from(self.store.len()).unwrap_or(u32::MAX)
    }

    /// `true` while the full id snapshot of the running query has not landed yet.
    pub fn matching_is_partial(&self) -> bool {
        !self.store.is_complete()
    }

    /// The hydrated summary at list position `index`, if its chunk is resident.
    pub fn item_at(&self, index: usize) -> Option<&ItemSummary> {
        self.store.get(index)
    }

    /// The hydrated summary of `id`, if its chunk is resident.
    pub fn item_by_id(&self, id: ItemId) -> Option<&ItemSummary> {
        self.store.get_by_id(id)
    }

    /// Applies `edit` to the resident row of `id` (optimistic edits); rows whose chunk is not
    /// resident simply re-hydrate from the database later.
    pub(crate) fn patch_item(&mut self, id: ItemId, edit: impl FnOnce(&mut ItemSummary)) {
        if let Some(summary) = self.store.get_mut_by_id(id) {
            edit(summary);
        }
    }

    /// Keeps the thumbnail path cache in step with a store update (new chunk paths in, evicted
    /// chunks' paths out).
    pub(crate) fn apply_store_update(&mut self, update: StoreUpdate) -> bool {
        for id in &update.evicted {
            self.item_media_paths.remove(id);
        }
        for (id, entry) in update.media {
            self.item_media_paths.insert(id, entry);
        }
        update.changed
    }

    /// Applies finished hydration chunks. Returns `true` when rows landed so the UI repaints.
    pub fn drain_hydration(&mut self) -> bool {
        let update = self.store.drain_deliveries();
        self.apply_store_update(update)
    }

    /// Asks for the rows around list position `index` (keyboard navigation, the viewer).
    pub fn request_items_around(&self, index: usize, radius: usize) {
        self.store.request_around(index, radius);
    }

    /// Resets or refreshes `tag_popup` whenever `selected_item_detail` is cleared to `None`.
    pub(crate) fn sync_tag_popup_after_detail_clear(&mut self) {
        if matches!(
            self.tag_popup.target,
            Some(crate::tag_suggest::TagFieldTarget::Item(_))
        ) && self.selected_item.is_none()
        {
            self.tag_popup = crate::tag_suggest::TagFieldPopup::default();
        } else if self.tag_popup.target.is_some() {
            self.refresh_tag_popup_cache();
        }
    }

    /// Synchronizes `selected_item_detail`, `inspector_extra`, and inline inspector editors
    /// whenever `selected_item` changes — working seamlessly in both live SQLite mode and
    /// demo/offline preview mode.
    ///
    /// In the interactive window the authoritative row is fetched on a worker thread
    /// ([`DesktopState::drain_aux`] applies it), so a click never waits on the DB mutex; the
    /// Info panel shows the summary the grid already has until the full detail lands. Headless
    /// snapshots and unit tests (no waker) stay synchronous and deterministic.
    pub fn sync_selected_detail(&mut self) {
        // Every selection change comes through here: crops, comment drafts and batch inspector
        // drafts belong to the selection they were typed for.
        self.drop_stale_crop();
        self.sync_comment_selection();
        self.sync_batch_edits_selection();
        let Some(id) = self.selected_item else {
            self.selected_item_detail = None;
            self.sync_tag_popup_after_detail_clear();
            return;
        };
        let locked_folders = self.locked_folder_ids_set();
        if !locked_folders.is_empty() {
            let known_locked = self
                .store
                .get_by_id(id)
                .is_some_and(|s| s.folders.iter().any(|f| locked_folders.contains(f)))
                || self.live_library.as_ref().is_some_and(|lib| {
                    lib.with_fresh_catalog_nonblocking(|cat| {
                        cat.is_item_in_folders(id, &locked_folders)
                    })
                    .unwrap_or(false)
                })
                || (self.live_library.is_none()
                    && (self
                        .active_folder
                        .is_some_and(|fid| locked_folders.contains(&fid))
                        || self
                            .selected_item_detail
                            .as_ref()
                            .filter(|d| d.id == id)
                            .is_some_and(|d| {
                                d.folders.iter().any(|f| locked_folders.contains(f))
                            })));
            if known_locked {
                self.selected_item = None;
                self.multi_selection.remove(&id);
                self.selected_item_detail = None;
                self.inspector_extra = None;
                self.sync_tag_popup_after_detail_clear();
                self.detail_generation.fetch_add(1, Ordering::SeqCst);
                return;
            }
        }
        if let Some(lib) = self.live_library.clone() {
            if let Some(waker) = self.waker.clone() {
                let generation = self.detail_generation.fetch_add(1, Ordering::SeqCst) + 1;
                if self
                    .selected_item_detail
                    .as_ref()
                    .is_none_or(|d| d.id != id)
                {
                    self.inspector_extra = None;
                    self.apply_fallback_detail(id);
                }
                let current = Arc::clone(&self.detail_generation);
                let inbox = Arc::clone(&self.aux_inbox);
                let cached_thumb = self.item_media_paths.get(&id).map(|(p, _)| p.clone());
                // Also capture adjacent viewer item IDs (`±1..=±radius`) for background full-res prefetch.
                let radius = usize::from(self.prefs.viewer_preload_radius.clamp(1, 5));
                let neighbor_ids: Vec<(ItemId, bool)> = if self.viewer_open {
                    self.viewer_neighbor_ids(id, radius)
                } else {
                    Vec::new()
                };
                self.detail_worker.submit(move || {
                    if current.load(Ordering::SeqCst) != generation {
                        return; // superseded before it even started
                    }
                    let result = lib
                        .get_item_detail_excluding(id, &locked_folders)
                        .map(|opt| {
                            opt.map(|(item, mut extra)| {
                                if current.load(Ordering::SeqCst) == generation {
                                    let thumb = cached_thumb
                                        .clone()
                                        .or_else(|| lib.resolve_thumb_for_item(id));
                                    let orig = lib.resolve_original_for_item(id);
                                    if let Some(preview_p) = thumb.as_ref().or(orig.as_ref()) {
                                        assets::prefetch_tile_eager(preview_p, waker.clone());
                                    }
                                    if matches!(
                                        item.kind,
                                        MediaKind::Image | MediaKind::AnimatedImage
                                    ) {
                                        if let Some(ref p) = orig
                                            && current.load(Ordering::SeqCst) == generation
                                        {
                                            extra.embedded_metadata =
                                                assets::read_embedded_metadata(p);
                                            extra.camera_exif = assets::read_camera_exif(p);
                                        }
                                        // Compute histogram from the small cached thumbnail first
                                        // (50× faster than re-decoding a 45 MP original!).
                                        let hist_src = thumb.as_ref().or(orig.as_ref());
                                        if let Some(hp) = hist_src
                                            && current.load(Ordering::SeqCst) == generation
                                        {
                                            extra.histogram = assets::compute_histogram(hp);
                                        }
                                    }
                                    extra.thumb_path = thumb;
                                    extra.original_path = orig;
                                }
                                (item, extra)
                            })
                        })
                        .map_err(|e| e.to_string());
                    if current.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let ocr_source = match &result {
                        Ok(Some((item, extra)))
                            if LiveLibrary::is_ocr_eligible_item(item.kind, &item.ext) =>
                        {
                            extra.original_path.clone()
                        }
                        _ => None,
                    };
                    let exif_source = match &result {
                        Ok(Some((item, extra)))
                            if item.kind == MediaKind::Image
                                && phoenix_db::exif::is_exif_capable_ext(&item.ext) =>
                        {
                            extra.original_path.clone().map(|path| (item.id, path))
                        }
                        _ => None,
                    };
                    inbox
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(AuxDelivery::Detail {
                            generation,
                            id,
                            result: Box::new(result),
                        });
                    waker();
                    // Speculatively prefetch full-resolution pixels for adjacent viewer items
                    // (`+1`, `-1` high-priority first, then `+2`, `-2`, `+3`, `-3`!).
                    for (nid, high_priority) in neighbor_ids {
                        if current.load(Ordering::SeqCst) != generation {
                            break;
                        }
                        if let Some(np) = lib.resolve_original_for_item(nid) {
                            assets::prefetch_full_pixels_with_priority(&np, high_priority);
                        }
                    }
                    if let Some(path) = ocr_source
                        && current.load(Ordering::SeqCst) == generation
                        && lib.queue_selected_ocr_if_stale(id, &path).unwrap_or(false)
                    {
                        inbox
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(AuxDelivery::OcrQueued);
                        waker();
                    }
                    // The user is looking at this file: bring its EXIF index row up to date if it
                    // was edited in place, which leaves the catalog size as it was. Last, because
                    // it may wait for the writer.
                    if let Some((id, path)) = exif_source
                        && current.load(Ordering::SeqCst) == generation
                    {
                        lib.refresh_item_exif_if_stale(id, &path);
                    }
                });
                return;
            }
            // Live SQLite library (headless/tests): fetch authoritative detail inline.
            match lib.get_item_detail_excluding(id, &locked_folders) {
                Ok(Some((item, mut extra))) => {
                    extra.thumb_path = lib.resolve_thumb_for_item(id);
                    extra.original_path = lib.resolve_original_for_item(id);
                    if matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage)
                        && let Some(ref p) = extra.original_path
                    {
                        extra.camera_exif = assets::read_camera_exif(p);
                    }
                    self.sync_inspector_editors_from(&item);
                    self.selected_item_detail = Some(item);
                    self.inspector_extra = Some(extra);
                    if self.tag_popup.target.is_some() {
                        self.refresh_tag_popup_cache();
                    }
                    return;
                }
                Ok(None) | Err(_) if !locked_folders.is_empty() => {
                    self.selected_item = None;
                    self.multi_selection.remove(&id);
                    self.selected_item_detail = None;
                    self.inspector_extra = None;
                    self.sync_tag_popup_after_detail_clear();
                    return;
                }
                _ => {}
            }
        }
        // Offline / demo fallback: keep rich detail if already matching this item, otherwise
        // synthesize a complete `Item` from the resident `ItemSummary` so the Info panel always works.
        if self
            .selected_item_detail
            .as_ref()
            .is_some_and(|d| d.id == id)
        {
            if let Some(detail) = self.selected_item_detail.clone() {
                self.sync_inspector_editors_from(&detail);
            }
            return;
        }
        self.apply_fallback_detail(id);
    }

    /// Synthesizes a complete `Item` for `id` from the grid's `ItemSummary` (no DB access).
    fn apply_fallback_detail(&mut self, id: ItemId) {
        let Some(summary) = self.store.get_by_id(id).cloned() else {
            return;
        };
        let item = Item {
            id: summary.id,
            eagle_id: EagleId(format!("ITEM{:05}", summary.id.0)),
            name: summary.name.clone(),
            ext: summary.ext.clone(),
            kind: summary.kind,
            size_bytes: summary.size_bytes,
            width: summary.width,
            height: summary.height,
            duration_ms: summary.duration_ms,
            created_at_ms: summary.created_at_ms,
            modified_at_ms: summary.created_at_ms,
            rating: summary.rating,
            content_rating: summary.content_rating,
            favourite: summary.favourite,
            seen: summary.seen,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: summary.thumbhash.clone(),
            folders: summary.folders.clone(),
            tags: Vec::new(),
            palettes: summary.palettes.clone(),
            eagle_extra_json: None,
        };
        self.sync_inspector_editors_from(&item);
        self.selected_item_detail = Some(item);
        if self.tag_popup.target.is_some() {
            self.refresh_tag_popup_cache();
        }
    }

    /// Applies finished off-thread lookups (folder covers, selection detail). Called from the
    /// Rune `poll` hook on the UI thread. Returns `true` when state changed.
    pub fn drain_aux(&mut self) -> bool {
        let deliveries =
            std::mem::take(&mut *self.aux_inbox.lock().unwrap_or_else(|e| e.into_inner()));
        let mut changed = false;
        let mut exif_refreshed = false;
        for delivery in deliveries {
            match delivery {
                AuxDelivery::ViewerPath {
                    generation,
                    pane,
                    id,
                    path,
                } => {
                    if generation != self.viewer_path_generation.load(Ordering::Acquire) {
                        continue;
                    }
                    let pending = &self.viewer_path_requests[pane];
                    if pending.get().is_some_and(|(requested, _)| requested == id) {
                        pending.set(None);
                        self.remember_viewer_path(id, path);
                        changed = true;
                    }
                }
                AuxDelivery::OpenWithFailed(message) => {
                    self.status_toast = Some(message);
                    changed = true;
                }
                AuxDelivery::FolderReordered {
                    folder,
                    moved_count,
                    result,
                } => match result {
                    Ok(Some(diff)) => {
                        self.finish_folder_reordered(folder, moved_count, diff);
                        changed = true;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.status_toast = Some(format!("Could not reorder folder: {err}"));
                        changed = true;
                    }
                },
                AuxDelivery::Scope { key, summary } => {
                    if self.scope_request == Some(key) {
                        // Cold or stale is not zero. Keep the previous good answer
                        // until the worker sees the rebuilt catalogue.
                        if let Some(summary) = summary {
                            self.scope_summary = Some(summary);
                            changed = true;
                        } else {
                            self.scope_request = None;
                            self.scope_retry = Some(std::time::Instant::now());
                        }
                    }
                }
                AuxDelivery::Covers {
                    generation,
                    requested,
                    covers,
                } => {
                    if generation != self.covers_generation.load(Ordering::Acquire) {
                        continue;
                    }
                    for id in requested {
                        self.covers_pending.remove(&id);
                        if !covers.contains_key(&id) {
                            self.covers_empty.insert(id);
                        } else {
                            self.covers_empty.remove(&id);
                        }
                    }
                    self.apply_covers(covers);
                    changed = true;
                }
                AuxDelivery::Detail {
                    generation,
                    id,
                    result,
                } => {
                    if generation != self.detail_generation.load(Ordering::SeqCst)
                        || self.selected_item != Some(id)
                    {
                        continue;
                    }
                    match *result {
                        Ok(Some((item, extra))) => {
                            let locked_folders = self.locked_folder_ids_set();
                            if !locked_folders.is_empty()
                                && item.folders.iter().any(|f| locked_folders.contains(f))
                            {
                                self.selected_item = None;
                                self.multi_selection.remove(&id);
                                self.selected_item_detail = None;
                                self.inspector_extra = None;
                                self.sync_tag_popup_after_detail_clear();
                                changed = true;
                                continue;
                            }
                            let fallback_path = extra.thumb_path.as_ref().or_else(|| {
                                matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage)
                                    .then_some(extra.original_path.as_ref())
                                    .flatten()
                            });
                            if let Some(p) = fallback_path {
                                let needs_seed = match self.item_media_paths.get(&id) {
                                    None => true,
                                    Some((existing, 0)) => assets::is_tile_backed_off(existing),
                                    Some(_) => false,
                                };
                                if needs_seed {
                                    self.item_media_paths.insert(id, (p.clone(), 0));
                                }
                            }
                            self.sync_inspector_editors_from(&item);
                            self.selected_item_detail = Some(item);
                            self.inspector_extra = Some(extra);
                            if self.tag_popup.target.is_some() {
                                self.refresh_tag_popup_cache();
                            }
                            changed = true;
                        }
                        Ok(None) | Err(_) if !self.locked_folder_ids_set().is_empty() => {
                            self.selected_item = None;
                            self.multi_selection.remove(&id);
                            self.selected_item_detail = None;
                            self.inspector_extra = None;
                            self.sync_tag_popup_after_detail_clear();
                            changed = true;
                        }
                        _ => {}
                    }
                }
                AuxDelivery::Counts { generation, counts } => {
                    if generation == self.counts_generation {
                        self.apply_counts_delivery(counts);
                        changed = true;
                    }
                }
                AuxDelivery::SmartFolderCounts { key, counts } => {
                    // Only the newest request's answer counts; an older one raced a change.
                    if self.smart_counts_key == Some(key) {
                        match counts {
                            Some(counts) => {
                                self.smart_folder_counts = counts;
                                changed = true;
                            }
                            // Not fresh: keep what is shown (the scope summary does the same)
                            // and recompute once the catalog is current.
                            None => self.smart_counts_key = None,
                        }
                    }
                }
                AuxDelivery::TrashPlan(plan) => {
                    self.apply_trash_plan(plan);
                    changed = true;
                }
                AuxDelivery::TrashEmptied(result) => {
                    self.finish_empty_trash(result);
                    changed = true;
                }
                AuxDelivery::FolderTree {
                    generation,
                    tag_catalog_generation,
                    snapshot,
                    result,
                } => {
                    self.apply_folder_tree_delivery(
                        generation,
                        tag_catalog_generation,
                        snapshot,
                        *result,
                    );
                    changed = true;
                }
                AuxDelivery::TagCatalog {
                    generation,
                    catalog,
                    groups,
                    members,
                    parents,
                } => {
                    if generation != self.tag_catalog_generation {
                        continue;
                    }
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
                    changed = true;
                }
                AuxDelivery::TagRecursiveCounts { generation, counts } => {
                    if generation == self.tag_counts_generation {
                        self.set_tag_recursive_counts(counts);
                        if self.filter_popover_open
                            && self.filter_ui.kind == crate::filter_ui::FilterKind::Tags
                        {
                            self.refresh_filter_tag_rows();
                        }
                        changed = true;
                    }
                }
                AuxDelivery::Originals(result) => {
                    self.accept_originals(*result);
                    changed = true;
                }
                AuxDelivery::Duplicates {
                    generation,
                    mode,
                    groups,
                    unhashed,
                } => {
                    // A scan superseded by a rescan, relock, or mode switch is dropped.
                    if generation == self.duplicates_generation && mode == self.duplicates_mode {
                        self.duplicate_groups = groups;
                        self.duplicates_unhashed = unhashed;
                        self.duplicates_loading = false;
                        changed = true;
                    }
                }
                AuxDelivery::MultiMeta {
                    key,
                    generation,
                    snapshot,
                } => {
                    if generation == self.multi_meta_generation.load(Ordering::SeqCst)
                        && self.multi_meta_pending.get() == Some((key, generation))
                    {
                        self.multi_meta_pending.set(None);
                        *self.multi_meta_cache.borrow_mut() = Some((key, generation, snapshot));
                        changed = true;
                    }
                }
                AuxDelivery::BoardHydration {
                    board_id,
                    meta_generation,
                    request_id,
                    queried_refs,
                    lookups,
                } => {
                    if self.apply_board_hydration_delivery(
                        board_id,
                        meta_generation,
                        request_id,
                        queried_refs,
                        lookups,
                    ) {
                        changed = true;
                    }
                }
                AuxDelivery::PhashBackfillDone => {
                    if self.active_view == ActiveView::Duplicates
                        && matches!(self.duplicates_mode, DuplicateMode::Similar(_))
                        && !self.duplicates_loading
                    {
                        self.reload_duplicates();
                        changed = true;
                    }
                }
                AuxDelivery::ExifBackfillDone => {
                    // One refresh answers every query that was waiting on the same pass.
                    if !exif_refreshed
                        && crate::filters::effective_exif_filter(&self.extra, &self.search_query)
                            .is_active()
                    {
                        exif_refreshed = true;
                        self.refresh_live_query();
                        changed = true;
                    }
                }
                AuxDelivery::OcrReindexDone {
                    lib_db_path,
                    result,
                } => {
                    if self
                        .live_library
                        .as_ref()
                        .is_some_and(|l| l.db_path == lib_db_path)
                    {
                        match result {
                            Ok(_) => {
                                if let Some(extra) = self.inspector_extra.as_mut() {
                                    extra.ocr_text = None;
                                    extra.ocr_indexed = false;
                                }
                                if self.prefs.ai_models.ocr.enabled {
                                    self.spawn_ocr_backfill_if_allowed();
                                    self.status_toast =
                                        Some("Cleared OCR cache — re-indexing library".to_string());
                                } else {
                                    self.status_toast = Some("Cleared OCR cache".to_string());
                                }
                            }
                            Err(e) => {
                                self.status_toast = Some(format!("Could not re-index OCR: {e}"));
                            }
                        }
                        changed = true;
                    }
                }
                AuxDelivery::OcrQueued => self.start_ocr_worker(true),
                AuxDelivery::OcrUpdated {
                    manual,
                    refresh_search,
                    item_id,
                    text,
                    error,
                } => {
                    if let Some(id) = item_id {
                        if manual && self.ocr_running_item == Some(id) {
                            self.ocr_running_item = None;
                        }
                        if self.selected_item == Some(id)
                            && text.is_some()
                            && let Some(extra) = self.inspector_extra.as_mut()
                        {
                            extra.ocr_indexed = true;
                            extra.ocr_text = text.filter(|t| !t.trim().is_empty());
                        }
                    }
                    if let Some(err) = error {
                        self.status_toast = Some(err);
                    } else if refresh_search
                        && !self.search_query.trim().is_empty()
                        && self.extra.scope.ocr_text
                    {
                        self.refresh_live_query();
                    }
                    changed = true;
                }
                AuxDelivery::Pairing(info) => {
                    self.apply_pairing_info(info);
                    changed = true;
                }
                AuxDelivery::ServerStatus { generation, info } => {
                    changed |= self.apply_server_status(generation, info);
                }
                AuxDelivery::PairedDevices { generation, result } => {
                    changed |= self.apply_paired_devices(generation, result);
                }
                AuxDelivery::PairedDeviceRevoked { id, name, result } => {
                    self.apply_paired_device_revoked(&id, &name, result);
                    changed = true;
                }
                AuxDelivery::TagStats(stats) => {
                    self.apply_tag_stats(stats);
                    changed = true;
                }
                AuxDelivery::TagsBrowser {
                    rev,
                    entries,
                    colors,
                } => {
                    if rev == self.tags_browser_rev {
                        self.tags_browser_loading = false;
                        self.tags_browser_cache = Some((rev, entries, colors));
                        changed = true;
                    }
                }
                AuxDelivery::Progress { label, fraction } => {
                    if self.task_busy && !self.export_cancel.load(Ordering::Acquire) {
                        self.progress_banner = Some((label, fraction));
                        changed = true;
                    }
                }
                AuxDelivery::Task(done) => {
                    self.finish_task(done);
                    changed = true;
                }
                AuxDelivery::PastedDownloads { downloads, failed } => {
                    if failed > 0 {
                        self.status_toast =
                            Some(format!("Could not download {failed} pasted URL(s)"));
                    }
                    if !downloads.is_empty() {
                        let paths = downloads.iter().map(|(path, _)| path.clone()).collect();
                        self.pasted_sources.extend(downloads);
                        self.import_paths(paths);
                    }
                    changed = true;
                }
            }
        }
        changed
    }

    /// Whether decoded thumbnails landed since the last poll (see [`assets::decode_epoch`]).
    /// The poll hook returns it so finished decodes repaint at once; at most one repaint per
    /// poll however many images finished.
    pub fn poll_decode_epoch(&mut self) -> bool {
        let epoch = assets::decode_epoch();
        let advanced = epoch != self.last_decode_epoch;
        self.last_decode_epoch = epoch;
        advanced
    }

    /// Whether a background Rec.709 grayscale conversion finished since the main window's last
    /// poll, signalling Rune to rebuild the viewer with the newly cached grayscale frame.
    pub fn poll_grayscale_epoch(&mut self) -> bool {
        crate::viewer::edit::poll_grayscale_epoch(&mut self.last_grayscale_epoch)
    }

    /// Separate grayscale completion epoch cursor for the detached viewer window's poll hook so
    /// the main window's poll never swallows a detached window repaint.
    pub fn poll_detached_grayscale_epoch(&mut self) -> bool {
        crate::viewer::edit::poll_grayscale_epoch(&mut self.last_detached_grayscale_epoch)
    }

    pub fn poll_font_preview_epoch(&mut self) -> bool {
        crate::viewer::poll_font_preview_epoch(&mut self.last_font_preview_epoch)
    }

    pub fn poll_detached_font_preview_epoch(&mut self) -> bool {
        crate::viewer::poll_font_preview_epoch(&mut self.last_detached_font_preview_epoch)
    }

    pub fn poll_model3d_preview_epoch(&mut self) -> bool {
        crate::viewer::poll_model3d_preview_epoch(&mut self.last_model3d_preview_epoch)
    }

    pub fn poll_detached_model3d_preview_epoch(&mut self) -> bool {
        crate::viewer::poll_model3d_preview_epoch(&mut self.last_detached_model3d_preview_epoch)
    }

    pub fn poll_bookmark_preview_epoch(&mut self) -> bool {
        crate::bookmark_preview::poll_bookmark_preview_epoch(&mut self.last_bookmark_preview_epoch)
    }

    pub fn poll_detached_bookmark_preview_epoch(&mut self) -> bool {
        crate::bookmark_preview::poll_bookmark_preview_epoch(
            &mut self.last_detached_bookmark_preview_epoch,
        )
    }

    pub fn poll_funscript_preview_epoch(&mut self) -> bool {
        crate::funscript::ui::poll_standalone_preview_epoch(&mut self.last_funscript_preview_epoch)
    }

    pub fn poll_detached_funscript_preview_epoch(&mut self) -> bool {
        crate::funscript::ui::poll_standalone_preview_epoch(
            &mut self.last_detached_funscript_preview_epoch,
        )
    }

    /// Resets the interactive 3D viewer turntable camera to the default hero 3/4 view.
    pub fn reset_viewer_model3d_camera(&mut self) {
        let iso = phoenix_media::model3d::CameraView::iso();
        self.viewer_model3d_azimuth = iso.azimuth_deg;
        self.viewer_model3d_elevation = iso.elevation_deg;
        self.viewer_model3d_wireframe = false;
    }

    /// Clears cached 3D model preview bitmaps/metadata and resets the turntable camera to default.
    pub fn reset_viewer_model3d_state(&mut self) {
        crate::viewer::clear_model3d_preview_cache();
        self.reset_viewer_model3d_camera();
    }

    /// Orbits the interactive 3D viewer turntable camera by `(delta_az, delta_el)` degrees.
    pub fn orbit_viewer_model3d(&mut self, delta_az: f32, delta_el: f32) {
        self.viewer_model3d_azimuth = (self.viewer_model3d_azimuth + delta_az).rem_euclid(360.0);
        self.viewer_model3d_elevation =
            (self.viewer_model3d_elevation + delta_el).clamp(-85.0, 85.0);
    }

    /// Installs a justified layout the packing worker finished (huge snapshots are packed
    /// off-thread, see [`crate::grid_layout::LayoutCache::resolve`]). `true` means the exact
    /// packing replaced a stand-in, so the poll hook repaints.
    pub fn drain_layout(&mut self) -> bool {
        self.layout_cache.borrow_mut().install_finished()
    }

    pub(crate) fn sync_inspector_editors_from(&mut self, item: &Item) {
        self.inspector_editing_name = false;
        self.inspector_name_input = item.name.clone();
        self.inspector_name_edit = TextEdit::new(&item.name);
        let note = item.annotation.as_deref().unwrap_or("");
        self.inspector_note_input = note.to_string();
        self.inspector_note_edit = TextEdit::new(note);
        let url = item.url.as_deref().unwrap_or("");
        self.inspector_url_input = url.to_string();
        self.inspector_url_edit = TextEdit::new(url);
    }

    /// Position of `id` in [`Self::folders`] (O(1) through the folder index).
    pub(crate) fn folder_slot(&self, id: FolderId) -> Option<usize> {
        self.with_folder_index(|index| index.folder_by_id.get(&id).copied())
    }

    /// Rebuilds the Subfolders bar of the open folder (after the tree was reloaded).
    pub(crate) fn refresh_subfolder_bar_pub(&mut self) {
        self.refresh_subfolder_bar();
    }

    /// Direct child folders of `parent` (`None` = top level) in manual sort order.
    pub fn child_folder_ids(&self, parent: Option<FolderId>) -> Vec<FolderId> {
        self.with_folder_index(|index| index.children_sorted.get(&parent).cloned())
            .unwrap_or_default()
    }

    /// The live query the grid shows right now (`None` on the Duplicates or Board screens).
    pub fn live_query(&self) -> Option<LiveQuery> {
        if matches!(self.active_view, ActiveView::Duplicates | ActiveView::Board) {
            return None;
        }
        let folder = match self.active_view {
            ActiveView::AllItems | ActiveView::Duplicates | ActiveView::Board => None,
            ActiveView::SetDetail | ActiveView::SetsGrid => self.active_folder,
        };
        let mut extra = self.extra.resolved(crate::filters::now_ms());
        extra.excluded_folders = self.locked_folder_ids_set();
        extra.tag_group_tags = self.active_tag_group.map(|gid| self.tag_ids_in_group(gid));
        Some(LiveQuery {
            folder,
            search: self.search_query.clone(),
            filter: self.filter.clone(),
            include_subfolders: self.include_subfolders,
            orientation: self.orientation_filter,
            color: self.active_color_filter,
            untagged_only: self.untagged_only,
            unsorted_only: self.unsorted_only,
            trash_view: self.trash_view,
            sort_key: self.sort_key,
            sort_dir: self.sort_dir,
            // Relative date presets are re-resolved on every run: they follow the clock.
            extra,
        })
    }

    /// Scrolls the item canvas back to the top.
    pub fn reset_scroll(&mut self) {
        self.pending_scroll.set(None);
        self.viewport.first_row = 0;
        self.viewport.sub_row_offset = 0.0;
    }

    /// Writes a layout-change rebase (see [`Self::pending_scroll`]) into the viewport. Called
    /// from the poll hook and before the wheel scrolls. Returns `true` when it did something.
    pub fn apply_pending_scroll(&mut self) -> bool {
        let Some(px) = self.pending_scroll.take() else {
            return false;
        };
        self.set_scroll_px(px);
        true
    }

    /// Re-runs the active SQLite query when backed by a live library, in two stages: a fast
    /// first-paint batch (so a folder or view shows content at once) and then the full id
    /// snapshot (interruptible, superseded by any newer query). Scroll position and selection
    /// are kept when the query is unchanged (a refresh after an edit); only a changed query
    /// resets the scroll to the top.
    pub fn refresh_live_query(&mut self) {
        self.sync_folder_sort();
        // Only a changed query (folder, view, search, filter, sort) scrolls back to the top.
        let query = self.live_query();
        let search_typing = query.as_ref().is_some_and(|next| {
            !next.search.trim().is_empty()
                && self
                    .last_query
                    .as_ref()
                    .is_some_and(|prev| prev.search != next.search)
        });
        let key_changed = query.is_some() && self.last_query != query;
        if key_changed {
            self.last_query.clone_from(&query);
            self.reset_scroll();
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        // Before any early return: a view without a query (Board) must pass a relock on as well.
        self.prune_stale_folder_unlocks();
        let valid_unlocked = self.valid_unlocked_folders();
        if lib.set_exif_unlocked_folders(&valid_unlocked) {
            self.spawn_ocr_backfill_if_allowed();
            self.spawn_siglip2_backfill_if_allowed();
        }
        // A new view is being requested: decodes queued for the old one are stale.
        assets::bump_decode_generation();
        self.refresh_subfolder_bar();
        let Some(query) = query else {
            return;
        };
        #[cfg(not(test))]
        if !self.is_read_only()
            && crate::filters::effective_exif_filter(&query.extra, &query.search).is_active()
        {
            let backfill_inbox = Arc::clone(&self.aux_inbox);
            let backfill_waker = self.waker.clone();
            LiveLibrary::spawn_exif_backfill_notifying(&lib, move || {
                backfill_inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::ExifBackfillDone);
                if let Some(waker) = &backfill_waker {
                    waker();
                }
            });
        }
        self.first_page_len = 0;
        let fetch_lib = Arc::clone(&lib);
        let scroll_gen = self.store.scroll_generation();
        self.store.attach(
            Arc::new(move |ids: &[u32]| {
                let start_gen = scroll_gen.load(Ordering::Acquire);
                fetch_lib
                    .hydrate_ids_cancellable(ids, &|| {
                        scroll_gen.load(Ordering::Acquire) != start_gen
                    })
                    .ok()
            }),
            self.waker.clone(),
        );
        let generation = self.query_generation.fetch_add(1, Ordering::SeqCst) + 1;
        // The older query's result is dead: stop its running statement now instead of letting it
        // burn CPU and hold the DB lock to completion.
        lib.interrupt_running_query();
        let Some(waker) = self.waker.clone() else {
            // Headless snapshots and unit tests stay synchronous and deterministic: the full
            // snapshot plus the first-paint chunks, applied inline.
            self.loading_query = false;
            let result = lib
                .query_snapshot_arc(&query, None)
                .map_err(|e| e.to_string());
            self.finish_snapshot(result);
            let update = self.store.hydrate_blocking(0, FIRST_PAINT_ITEMS);
            self.apply_store_update(update);
            self.refresh_view_folder_covers();
            return;
        };

        // INSTANT PATH (< 1.5 ms, zero lag, zero stale-folder flash!):
        // When `FastCatalog` is warm, no FTS5/manual order is needed, and the query hits either
        // an O(1) cached smart view / recent query or <= 250,000 matches, install the exact new
        // `QuerySnapshot` synchronously on this frame, prune stale `item_media_paths` entries
        // (zero leak across folder switches), pre-decode cached thumbnails, and wake the 4
        // parallel hydration workers for the top 64 visible items.
        if !search_typing && let Some(snap) = lib.try_fast_snapshot_sync(&query) {
            self.loading_query = false;
            self.first_page_len = 0;
            let prefix_len = snap.ids.len().min(64);
            let prefix_ids: Vec<u32> = snap.ids[..prefix_len].to_vec();
            let cached_paths = lib.cached_thumb_paths(&prefix_ids);
            let update = self.store.install_refreshed_snapshot(snap, true, 0);
            self.apply_store_update(update);
            if key_changed {
                self.retain_query_media_paths();
            }
            // Pre-decode the exact top 36 items in reverse order so item 0 sits on top of the LIFO queue.
            for &id in prefix_ids.iter().take(36).rev() {
                if let Some((path, 0)) = cached_paths.get(&ItemId(id)) {
                    assets::prefetch_tile_eager(path, waker.clone());
                }
            }
            for (item_id, entry) in cached_paths {
                self.item_media_paths.insert(item_id, entry);
            }
            self.after_list_installed();
            if prefix_len > 0 {
                self.store.request_range(0, prefix_len, 0);
            }
            self.refresh_view_folder_covers();
            return;
        }

        // Fallback async path (initial ~1s catalog warmup, FTS5 >= 3 char search, or manual order):
        // when switching folders/views (not typing search), immediately clear stale old-folder rows
        // so the UI never freezes on the old folder and then flashes to the new one.
        if key_changed && !search_typing {
            let update = self
                .store
                .install_snapshot(Arc::new(QuerySnapshot::empty()), false, 0);
            self.apply_store_update(update);
            self.viewport.total_items = 0;
        }
        self.loading_query = true;
        let cancel = QueryCancel {
            current: Arc::clone(&self.query_generation),
            mine: generation,
        };
        let inbox = Arc::clone(&self.query_inbox);
        // The first-paint stage only helps when the list is about to change; a same-query
        // refresh keeps showing the old list (and its scroll position) until the snapshot swaps in.
        let first_paint = key_changed || self.store.is_empty();
        self.query_worker.submit(move || {
            if search_typing {
                // Brief interruptible debounce while typing search text so rapid keystrokes
                // don't hammer SQLite with intermediate 1-2 char LIKE / FTS5 scans.
                for _ in 0..9 {
                    if cancel.cancelled() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            if cancel.cancelled() {
                return; // superseded before it even started
            }
            if first_paint {
                let result = query_lib_first(&lib, &query, &cancel);
                let complete = result
                    .as_ref()
                    .map(|page| page.items.len() < LIVE_FIRST_PAINT_ITEMS)
                    .unwrap_or(true);
                if cancel.cancelled() {
                    return;
                }
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(QueryDelivery::First {
                        generation,
                        result,
                        complete,
                    });
                waker();
                if complete {
                    return; // the first page already holds every match
                }
            }
            // While the initial/rebuilding `FastCatalog` is actively scanning `items`, wait
            // interruptibly for it to finish instead of launching a competing 1.5M-row SQLite
            // snapshot scan. The first-paint page was already delivered above, and if the build
            // fails or does not install a catalog, `query_snapshot_arc` falls back to SQL.
            if lib.is_catalog_building()
                && !crate::fast_catalog::needs_sql_manual_order(&query)
                && !lib.catalog_is_fresh()
            {
                lib.wait_for_catalog_build(Some(&cancel));
                if cancel.cancelled() {
                    return;
                }
            }
            let result = lib
                .query_snapshot_arc(&query, Some(&cancel))
                .map_err(|e| e.to_string());
            if cancel.cancelled() {
                return; // user already asked for something newer
            }
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(QueryDelivery::Snapshot { generation, result });
            waker();
        });
        // After the first query stage is on its way, so it gets the DB lock first.
        self.refresh_view_folder_covers();
    }

    /// Resolves covers for the folders the Sets screen is about to show (off the UI thread).
    fn refresh_view_folder_covers(&mut self) {
        if self.active_view != ActiveView::SetsGrid {
            return;
        }
        let parent = self.active_folder;
        let mut visible: Vec<FolderId> = self
            .child_folders(parent)
            .into_iter()
            .map(|f| f.id)
            .take(48)
            .collect();
        if visible.is_empty() {
            visible = self.folders.iter().map(|f| f.id).take(48).collect();
        }
        self.refresh_visible_folder_covers(&visible);
    }

    /// Applies finished background query stages if they are still the newest query's. Called
    /// from the Rune `poll` hook on the UI thread. Returns `true` when state changed.
    pub fn drain_live_query(&mut self) -> bool {
        let deliveries =
            std::mem::take(&mut *self.query_inbox.lock().unwrap_or_else(|e| e.into_inner()));
        let mut changed = false;
        for delivery in deliveries {
            if delivery.generation() != self.query_generation.load(Ordering::SeqCst) {
                continue;
            }
            match delivery {
                QueryDelivery::First {
                    result, complete, ..
                } => {
                    if complete {
                        self.loading_query = false;
                    }
                    self.finish_first_page(result, complete);
                }
                QueryDelivery::Snapshot { result, .. } => {
                    self.loading_query = false;
                    self.finish_snapshot(result);
                }
            }
            changed = true;
        }
        changed
    }

    /// Installs the first-paint page of a changed query.
    fn finish_first_page(&mut self, result: Result<LiveQueryPage, String>, complete: bool) {
        let page = match result {
            Ok(page) => page,
            Err(e) => {
                self.status_toast = Some(format!("Library query failed: {e}"));
                return;
            }
        };
        // The new list replaces the old one: whatever the old one still had queued to decode
        // is stale from here on.
        assets::bump_decode_generation();
        self.first_page_len = if complete { 0 } else { page.items.len() };
        let update = self
            .store
            .install_first_page(page.items, page.media_paths, complete);
        self.apply_store_update(update);
        self.after_list_installed();
    }

    /// Retained chunks stay on screen during a refresh. Keep their thumbnails
    /// too, including those beyond the 64-item prefix. A cold lookup would
    /// sort the entire library on the UI thread, so visit only resident rows.
    fn retain_query_media_paths(&mut self) {
        let store = &self.store;
        if store.snapshot().has_lookup() {
            self.item_media_paths.retain(|id, _| store.contains(*id));
        } else {
            let resident: HashSet<_> = store.resident().map(|row| row.id).collect();
            self.item_media_paths.retain(|id, _| resident.contains(id));
        }
    }

    /// Installs the full id snapshot.
    fn finish_snapshot(&mut self, result: Result<Arc<QuerySnapshot>, String>) {
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(e) => {
                self.status_toast = Some(format!("Library query failed: {e}"));
                return;
            }
        };
        let retain = std::mem::take(&mut self.first_page_len);
        // Only bump decode_generation when no first-paint page already seeded these visible tiles,
        // so the full snapshot landing 1-2s later never cancels in-flight visible thumbnail decodes.
        if retain == 0 {
            assets::bump_decode_generation();
        }
        let update = self
            .store
            .install_refreshed_snapshot(snapshot, true, retain);
        self.apply_store_update(update);
        self.after_list_installed();
    }

    /// Re-establishes the selection and viewport bookkeeping after a new list was installed.
    /// The scroll position is never touched here: the query-change reset happens when the
    /// query is issued, so a same-query refresh keeps it.
    fn after_list_installed(&mut self) {
        // A write can leave the catalogue stale without moving its stamp (an import into a
        // manually sorted set lists from SQL). A new list means the data may have changed, so
        // the next poll asks for the strip summary again; a cold answer keeps the old value.
        self.scope_request = None;
        self.viewport.total_items = self.store.len() as u32;
        if let Some(first) = self.store.first_id() {
            let selected_in_list = self.selected_item.is_some_and(|selected| {
                let snap = self.store.snapshot();
                if snap.has_lookup() {
                    self.store.contains(selected)
                } else {
                    // Avoid triggering a synchronous UI-thread sort while background lookup
                    // warm-up is running; check only the visible prefix in O(1).
                    snap.ids.iter().take(64).any(|&id| id == selected.0)
                }
            });
            if !selected_in_list {
                self.selected_item = Some(first);
                self.multi_selection.clear();
                self.multi_selection.insert(first);
            }
        } else {
            self.selected_item = None;
            self.selected_item_detail = None;
            self.multi_selection.clear();
        }
        self.sync_selected_detail();
        self.enqueue_siglip2_viewport_and_folder();
    }

    /// Independent of the current filters. Poll while the catalogue is cold:
    /// the background build can finish without causing any other UI event.
    pub fn poll_scope_summary(&mut self) -> Option<std::time::Duration> {
        let lib = self.live_library.clone()?;
        let wake = self.waker.clone()?;
        let folder = self.active_folder?;
        if self.active_subfolders.is_empty() && self.active_view != ActiveView::SetsGrid {
            return None;
        }
        const RETRY: std::time::Duration = std::time::Duration::from_millis(500);
        let Some(stamp) = lib.catalog_stamp() else {
            self.scope_request = None;
            self.scope_retry = None;
            return Some(RETRY);
        };
        if let Some(last) = self.scope_retry
            && let Some(wait) = RETRY.checked_sub(last.elapsed())
        {
            return Some(wait);
        }
        self.scope_retry = None;
        let key = (folder, stamp);
        if self.scope_request == Some(key) {
            return None;
        }
        self.scope_request = Some(key);
        let inbox = self.aux_inbox.clone();
        self.scope_worker.submit(move || {
            let summary = lib.with_fresh_catalog(|cat| ScopeSummary::from_catalog(cat, folder));
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::Scope { key, summary });
            wake();
        });
        None
    }

    /// Rebuilds `active_subfolders` for the open folder (an in-memory index lookup) and resolves
    /// their covers on a worker thread.
    pub(crate) fn refresh_subfolder_bar(&mut self) {
        self.active_subfolders = match (self.active_view, self.active_folder) {
            (ActiveView::SetDetail, Some(fid)) if !self.is_folder_locked(fid) => self
                .child_folder_ids(Some(fid))
                .into_iter()
                .take(2_000)
                .collect(),
            _ => Vec::new(),
        };
        if !self.active_subfolders.is_empty() {
            let kids: Vec<FolderId> = self
                .active_subfolders
                .iter()
                .copied()
                .filter(|&kid| !self.is_folder_locked(kid))
                .collect();
            if !kids.is_empty() {
                self.refresh_visible_folder_covers(&kids);
            }
        }
    }

    /// Opens a folder at any depth. Never assumes a category/creator/set hierarchy: the folder
    /// view shows the folder's items (plus descendants when `include_subfolders`) and, when it has
    /// child folders, a compact Subfolders bar above them.
    /// Clears any typed password or stale wrong-password error from the per-folder unlock prompt
    /// when switching folders or leaving a folder view.
    pub fn reset_folder_unlock_prompt(&mut self) {
        self.folder_unlock_input.clear();
        self.folder_unlock_edit = TextEdit::default();
        self.folder_unlock_error = None;
    }

    pub fn open_folder_generic(&mut self, folder_id: FolderId) {
        self.cancel_board_crop();
        let changed_folder =
            self.active_folder != Some(folder_id) || self.active_view != ActiveView::SetDetail;
        self.push_nav_history();
        if changed_folder {
            self.reset_folder_unlock_prompt();
        }
        self.active_view = ActiveView::SetDetail;
        self.active_folder = Some(folder_id);
        self.active_smart_folder = None;
        self.active_tag_group = None;
        self.trash_view = false;
        self.untagged_only = false;
        self.unsorted_only = false;
        self.tags_browser_open = false;
        self.sidebar_expanded.insert(folder_id);
        self.touch_folder_rows();
        self.reset_scroll();
        if self.live_library.is_none() {
            self.refresh_subfolder_bar();
        }
        self.refresh_live_query();
    }

    /// Opens the library root (`All items`) as a history entry, leaving any folder scope or
    /// smart view behind (the `▴` button of the folder bar at a top-level folder).
    pub fn open_library_root(&mut self) {
        self.cancel_board_crop();
        self.push_nav_history();
        self.reset_folder_unlock_prompt();
        self.active_view = ActiveView::AllItems;
        self.active_folder = None;
        self.active_smart_folder = None;
        self.active_tag_group = None;
        self.trash_view = false;
        self.untagged_only = false;
        self.unsorted_only = false;
        self.tags_browser_open = false;
        self.hovered_set = None;
        self.reset_scroll();
        if self.live_library.is_none() {
            self.refresh_subfolder_bar();
        }
        self.refresh_live_query();
    }

    // ── Navigation history ───────────────────────────────────────────────────────────────

    fn nav_snapshot(&self) -> NavSnapshot {
        NavSnapshot {
            active_view: self.active_view,
            active_folder: self.active_folder,
            include_subfolders: self.include_subfolders,
            search_query: self.search_query.clone(),
            untagged_only: self.untagged_only,
            unsorted_only: self.unsorted_only,
            trash_view: self.trash_view,
            active_smart_folder: self.active_smart_folder.clone(),
            active_board_id: self.board.active_board_id.clone(),
            active_tag_group: self.active_tag_group,
            filter: self.filter.clone(),
            extra: self.extra.clone(),
            active_color_filter: self.active_color_filter,
            orientation_filter: self.orientation_filter,
        }
    }

    /// Records the current location on the back stack (call before navigating) and clears the
    /// forward stack. Consecutive identical locations are not duplicated.
    pub fn push_nav_history(&mut self) {
        let snap = self.nav_snapshot();
        if self.nav_back.last() != Some(&snap) {
            self.nav_back.push(snap);
            if self.nav_back.len() > NAV_HISTORY_LIMIT {
                self.nav_back.remove(0);
            }
        }
        self.nav_forward.clear();
    }

    pub fn can_navigate_back(&self) -> bool {
        !self.nav_back.is_empty()
    }

    pub fn can_navigate_forward(&self) -> bool {
        !self.nav_forward.is_empty()
    }

    pub fn navigate_back(&mut self) {
        let Some(prev) = self.nav_back.pop() else {
            return;
        };
        let current = self.nav_snapshot();
        self.nav_forward.push(current);
        self.restore_nav(prev);
    }

    pub fn navigate_forward(&mut self) {
        let Some(next) = self.nav_forward.pop() else {
            return;
        };
        let current = self.nav_snapshot();
        self.nav_back.push(current);
        self.restore_nav(next);
    }

    fn restore_nav(&mut self, snap: NavSnapshot) {
        self.cancel_board_crop();
        if self.active_folder != snap.active_folder || self.active_view != snap.active_view {
            self.reset_folder_unlock_prompt();
        }
        self.active_view = snap.active_view;
        self.active_folder = snap.active_folder;
        self.include_subfolders = snap.include_subfolders;
        self.search_query = snap.search_query;
        self.untagged_only = snap.untagged_only;
        self.unsorted_only = snap.unsorted_only;
        self.trash_view = snap.trash_view;
        self.active_smart_folder = snap.active_smart_folder;
        self.board.active_board_id = snap.active_board_id;
        self.active_tag_group = snap.active_tag_group;
        self.filter = snap.filter;
        self.extra = snap.extra;
        self.active_color_filter = snap.active_color_filter;
        self.orientation_filter = snap.orientation_filter;
        // Drop any in-flight semantic text encode from the view we just left and sync the
        // semantic query state to the restored navigation snapshot.
        let next_gen = self
            .ai_rt
            .lock()
            .siglip2
            .semantic_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        self.semantic_query_generation = next_gen;
        self.semantic_busy = false;
        self.semantic_note = None;
        self.semantic_query_text =
            if self.extra.scope.visual_meaning && self.extra.semantic.is_some() {
                self.semantic_free_text()
            } else {
                String::new()
            };
        if self.extra.scope.visual_meaning
            && self.extra.semantic.is_none()
            && !self.semantic_free_text().is_empty()
        {
            self.trigger_semantic_search();
        }
        self.reset_scroll();
        if self.active_view == ActiveView::Duplicates {
            self.reload_duplicates();
        }
        if self.active_view == ActiveView::Board {
            self.ensure_active_board_cache();
        }
        self.refresh_live_query();
        self.refresh_subfolder_bar();
    }

    // ── Duplicates, pairing, smart-folder persistence ───────────────────────────────────

    /// Opens the duplicate finder view and scans the library.
    pub fn open_duplicates_view(&mut self) {
        self.cancel_board_crop();
        self.push_nav_history();
        self.reset_folder_unlock_prompt();
        self.active_view = ActiveView::Duplicates;
        self.active_folder = None;
        self.reload_duplicates();
        self.refresh_subfolder_bar();
    }

    /// Re-runs the duplicate scan (up to 200 groups) in the current [`DuplicateMode`] off the UI
    /// thread in interactive mode, excluding currently locked folders.
    pub fn reload_duplicates(&mut self) {
        self.duplicates_generation = self.duplicates_generation.wrapping_add(1);
        let generation = self.duplicates_generation;
        let Some(lib) = self.live_library.clone() else {
            self.duplicate_groups.clear();
            self.duplicates_unhashed = 0;
            self.duplicates_loading = false;
            return;
        };
        let mode = self.duplicates_mode;
        let locked_folders = self.locked_folder_ids_set();
        let Some(waker) = self.waker.clone() else {
            let (groups, unhashed) = scan_duplicates(&lib, mode, &locked_folders);
            self.duplicate_groups = groups;
            self.duplicates_unhashed = unhashed;
            self.duplicates_loading = false;
            return;
        };
        // Similar mode only sees hashed images: make sure the backfill covers anything synced
        // or imported without a hash since it last ran (a no-op while it is running).
        #[cfg(not(test))]
        if matches!(mode, DuplicateMode::Similar(_)) {
            let backfill_inbox = Arc::clone(&self.aux_inbox);
            let backfill_waker = waker.clone();
            LiveLibrary::spawn_phash_backfill_notifying(&lib, move || {
                backfill_inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::PhashBackfillDone);
                backfill_waker();
            });
        }
        self.duplicates_loading = true;
        let inbox = Arc::clone(&self.aux_inbox);
        self.duplicates_worker.submit(move || {
            let (groups, unhashed) = scan_duplicates(&lib, mode, &locked_folders);
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::Duplicates {
                    generation,
                    mode,
                    groups,
                    unhashed,
                });
            waker();
        });
    }

    /// Switches the Duplicate Finder to `mode` and rescans (a no-op when it is already there).
    pub fn set_duplicates_mode(&mut self, mode: DuplicateMode) {
        if self.duplicates_mode == mode {
            return;
        }
        self.duplicates_mode = mode;
        // The old mode's groups are not this mode's answer: show the scan, not stale groups.
        self.duplicate_groups.clear();
        self.duplicates_unhashed = 0;
        self.reload_duplicates();
    }

    /// Loads All Tags browser data off the UI thread (cached until `invalidate_tags_browser`).
    pub fn ensure_tags_browser_loaded(&mut self) {
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let rev = self.tags_browser_rev;
        if self
            .tags_browser_cache
            .as_ref()
            .is_some_and(|(cached_rev, _, _)| *cached_rev == rev)
        {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            let entries = lib.top_tags(300);
            let colors = lib.tag_group_colors();
            self.tags_browser_cache = Some((rev, entries, colors));
            self.tags_browser_loading = false;
            return;
        };
        if self.tags_browser_loading {
            return;
        }
        self.tags_browser_loading = true;
        let inbox = Arc::clone(&self.aux_inbox);
        self.tags_worker.submit(move || {
            let entries = lib.top_tags(300);
            let colors = lib.tag_group_colors();
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::TagsBrowser {
                    rev,
                    entries,
                    colors,
                });
            waker();
        });
    }

    /// Marks the cached All Tags browser payload stale after any tag mutation.
    pub fn invalidate_tags_browser(&mut self) {
        self.tags_browser_rev = self.tags_browser_rev.wrapping_add(1);
        self.tags_browser_cache = None;
        self.tags_browser_loading = false;
        if self.tag_popup.target.is_some() {
            self.refresh_tag_popup_cache();
        }
    }

    /// Looks up a tag group by id.
    pub fn tag_group(&self, id: TagGroupId) -> Option<&TagGroup> {
        self.tag_groups.iter().find(|g| g.id == id)
    }

    /// Every tag id belonging to tag group `id`.
    /// Uses the authoritative DB membership map when populated, falling back to matching the
    /// group name in `tag_catalog` for headless/demo states.
    pub fn tag_ids_in_group(&self, id: TagGroupId) -> Vec<TagId> {
        if let Some(members) = self.tag_group_members.get(&id) {
            return members.clone();
        }
        if self.live_library.is_some() {
            return Vec::new();
        }
        let Some(group) = self.tag_group(id) else {
            return Vec::new();
        };
        let mut ids: Vec<TagId> = self
            .tag_catalog
            .iter()
            .filter(|(_, info)| info.group == group.name)
            .map(|(tid, _)| *tid)
            .collect();
        ids.sort_by_key(|t| t.0);
        ids
    }

    /// Collapses or expands a tag group section in the All Tags browser.
    pub fn toggle_tag_group_collapsed(&mut self, section: &TagSection) {
        if !self.collapsed_tag_groups.remove(section) {
            self.collapsed_tag_groups.insert(section.clone());
        }
    }

    /// Whether a tag group section is currently collapsed in the All Tags browser.
    pub fn is_tag_group_collapsed(&self, section: &TagSection) -> bool {
        self.collapsed_tag_groups.contains(section)
    }

    /// Filters the library grid to non-trashed items carrying at least one tag in group `id`
    /// (respecting locked-folder exclusions via [`Self::live_query`]).
    pub fn apply_tag_group_filter(&mut self, id: TagGroupId) {
        let Some(name) = self.tag_group(id).map(|g| g.name.clone()) else {
            return;
        };
        self.push_nav_history();
        self.cancel_board_crop();
        self.reset_folder_unlock_prompt();
        self.active_folder = None;
        self.clear_filter_criteria();
        self.trash_view = false;
        self.untagged_only = false;
        self.unsorted_only = false;
        self.tags_browser_open = false;
        self.active_smart_folder = None;
        self.active_view = ActiveView::AllItems;
        self.active_tag_group = Some(id);
        self.reset_scroll();
        self.refresh_live_query();
        self.status_toast = Some(format!("Tag Group: {name}"));
    }

    /// Applies a `DaemonPairingInfo` reply and preserves any custom URL override the user typed.
    pub fn apply_pairing_info(&mut self, info: crate::library::DaemonPairingInfo) {
        self.server_status_gen = self.server_status_gen.wrapping_add(1);
        if info.daemon_reachable {
            self.server_status_startup_retries = SERVER_STATUS_STARTUP_ATTEMPTS;
        }
        self.pairing_daemon_reachable = info.daemon_reachable;
        // Explicit pairing replies never ask for the tool list: keep the last count while the
        // server stays reachable, and forget it once it is gone.
        if !info.daemon_reachable {
            self.mcp_tool_count = None;
        } else if info.mcp_tool_count.is_some() {
            self.mcp_tool_count = info.mcp_tool_count;
        }
        self.pairing_lan_enabled = info.lan_enabled;
        self.pairing_uri = info.pairing_uri;
        self.pairing_urls = info.urls;
        self.pairing_error = info.error;
        self.pairing_busy = false;
        if let Some(devices) = info.paired_devices
            && self.paired_device_revoking.is_none()
        {
            self.paired_devices = devices;
            self.paired_devices_loading = false;
            self.paired_devices_error = None;
            if let Some(target) = self.paired_device_confirm_revoke.as_deref()
                && !self.paired_devices.iter().any(|d| d.id == target)
            {
                self.paired_device_confirm_revoke = None;
            }
        }
        if self.pairing_custom_url.trim().is_empty() {
            let saved = self.prefs.pairing_url_override.trim();
            // An unsupported address saved by an older build needs correction in the
            // editor. Do not silently substitute the first LAN address for it.
            if !saved.is_empty() {
                self.pairing_custom_url = saved.to_string();
                self.pairing_url_edit = TextEdit::new(&self.pairing_custom_url);
            } else if let Some(first) = self
                .pairing_uri
                .as_deref()
                .and_then(extract_pairing_url_param)
                .or_else(|| self.pairing_urls.first().cloned())
            {
                self.pairing_custom_url = first;
                self.pairing_url_edit = TextEdit::new(&self.pairing_custom_url);
            }
        }
    }

    /// Sets a custom URL (Tailscale, LAN, reverse proxy, or any host) for mobile QR & link pairing.
    /// Only valid URLs (or empty, to clear) are persisted to prefs so an in-progress typo can never
    /// lock out pairing across restarts.
    pub fn set_pairing_custom_url(&mut self, raw: String) {
        self.pairing_custom_url = raw.clone();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if !self.prefs.pairing_url_override.is_empty() {
                self.prefs.pairing_url_override.clear();
                self.save_prefs();
            }
        } else if normalize_custom_pairing_url(trimmed, 47120).is_some()
            && self.prefs.pairing_url_override != trimmed
        {
            self.prefs.pairing_url_override = trimmed.to_string();
            self.save_prefs();
        }
    }

    /// While the address is invalid the editor stays open, but no QR or clipboard action
    /// should silently point at a different server.
    pub fn effective_pairing_uri(&self) -> Option<String> {
        let base = self.pairing_uri.as_deref()?;
        let custom = self.pairing_custom_url.trim();
        if custom.is_empty() {
            return Some(base.to_string());
        }
        rebuild_pairing_uri_with_url(base, custom)
    }

    /// Surfaces a one-time status toast when video scrubbing discovers `ffmpeg` is missing.
    pub fn flush_scrub_unavailable_toast(&mut self) -> bool {
        if self.scrub.take_unavailable_notice() {
            self.status_toast = Some(crate::video_scrub::MISSING_FFMPEG_TOAST.to_string());
            true
        } else {
            false
        }
    }

    /// Dismisses the top-center toast AND clears any filter linked to it (e.g. tag or color toast).
    pub fn dismiss_status_toast(&mut self) {
        self.status_toast = None;
        self.status_toast_seen = None;
        self.status_toast_at_s = None;
        self.status_toast_undoable = None;
        self.toast_reveal_path = None;
        if let Some(link) = self.status_toast_filter.take() {
            match link {
                ToastFilterLink::Tag(tag_id) => {
                    let before = self.filter.tags.len();
                    self.filter.tags.retain(|p| {
                        !matches!(
                            p,
                            phoenix_core::TagPredicate::Has(id)
                                | phoenix_core::TagPredicate::Not(id)
                                | phoenix_core::TagPredicate::HasExact(id)
                                | phoenix_core::TagPredicate::NotExact(id)
                                if *id == tag_id
                        )
                    });
                    if self.filter.tags.len() != before {
                        self.refresh_live_query();
                    }
                }
                ToastFilterLink::ColorBin(bin) => {
                    let before = self.filter.oklab_bins.len();
                    self.filter.oklab_bins.retain(|b| *b != bin);
                    if self.filter.oklab_bins.len() != before {
                        self.refresh_live_query();
                    }
                }
            }
        }
        self.show_next_pending_notice();
    }

    /// Advances the auto-dismiss timer for transient (non-filter-linked) status toasts and the
    /// header zoom slider badge. Returns `true` when either changed state.
    pub fn tick_status_toast(&mut self, now_s: f64) -> bool {
        let mut changed = false;
        if let Some(until) = self.zoom_badge_until_s
            && !self.zoom_slider_dragging
        {
            if until.is_infinite() {
                // Stamped by a press whose clock may be stale: the hold starts now.
                self.zoom_badge_until_s = Some(now_s + ZOOM_BADGE_HOLD_S);
            } else if now_s >= until {
                self.zoom_badge_until_s = None;
                changed = true;
            }
        }
        let recorded = self.toast_edit_marker();
        let fresh_edit = recorded != self.status_toast_recorded;
        self.status_toast_recorded = recorded;
        let Some(cur) = self.status_toast.as_deref() else {
            self.status_toast_seen = None;
            self.status_toast_at_s = None;
            self.status_toast_undoable = None;
            self.toast_reveal_path = None;
            return changed;
        };
        if self.toast_reveal_target().is_none() {
            self.toast_reveal_path = None;
        }
        if self.status_toast_filter.is_some() {
            return changed;
        }
        if self.status_toast_seen.as_deref() != Some(cur) {
            self.status_toast_undoable = Some(fresh_edit && self.toast_reveal_target().is_none());
            self.status_toast_seen = Some(cur.to_string());
            self.status_toast_at_s = Some(now_s);
            return changed;
        }
        let actionable =
            self.status_toast_undoable == Some(true) || self.toast_reveal_target().is_some();
        let ttl = toast_duration_s(cur, actionable);
        if let Some(since) = self.status_toast_at_s
            && now_s - since >= ttl
        {
            self.status_toast = None;
            self.status_toast_seen = None;
            self.status_toast_at_s = None;
            self.status_toast_undoable = None;
            self.toast_reveal_path = None;
            self.show_next_pending_notice();
            return true;
        }
        changed
    }

    /// Whether the toast on screen offers Undo: it reports an edit that was just recorded. Before
    /// the poll has seen a new toast, "an Undo step was recorded since the last poll" stands in,
    /// so the button is there from the first frame.
    pub fn status_toast_offers_undo(&self) -> bool {
        if self.toast_reveal_target().is_some() {
            return false;
        }
        if let Some(target) = self.toast_undo_target() {
            return match target {
                ToastUndo::AssistantChange(id) => {
                    self.applied_history.last().is_some_and(|cs| cs.id == id)
                }
                ToastUndo::DeletedThread => self.assistant_deleted_thread.is_some(),
            };
        }
        self.undo.can_undo()
            && self
                .status_toast_undoable
                .unwrap_or_else(|| self.toast_edit_marker() != self.status_toast_recorded)
    }

    /// Moves whenever an edit is recorded for Undo (the desktop stack or an assistant change set).
    fn toast_edit_marker(&self) -> u64 {
        self.undo.recorded_count() + self.toast_undo_marks
    }

    /// Shows `message` with an Undo pill that undoes `target` (not the Ctrl+Z stack).
    pub fn toast_with_undo(&mut self, message: String, target: ToastUndo) {
        self.status_toast_filter = None;
        self.toast_reveal_path = None;
        self.toast_undo = Some((message.clone(), target));
        self.toast_undo_marks += 1;
        self.status_toast = Some(message);
    }

    /// Shows `message` with a one-click Reveal pill that reveals `path` in the OS file manager.
    pub fn toast_with_reveal(&mut self, message: String, path: PathBuf) {
        self.status_toast_filter = None;
        self.toast_undo = None;
        self.status_toast_undoable = Some(false);
        self.status_toast_seen = None;
        self.status_toast_at_s = None;
        self.toast_reveal_path = Some((message.clone(), path));
        self.status_toast = Some(message);
    }

    /// The path offered by the toast's Reveal pill, when the matching toast is still on screen.
    pub fn toast_reveal_target(&self) -> Option<&PathBuf> {
        let (text, path) = self.toast_reveal_path.as_ref()?;
        (self.status_toast.as_deref() == Some(text.as_str())).then_some(path)
    }

    /// Reveals the file attached to the active completion toast using the platform reveal helper.
    pub fn reveal_from_toast(&mut self, tx: &mut rune::Tx) {
        if self.is_locked() {
            self.toast_reveal_path = None;
            return;
        }
        let Some(path) = self.toast_reveal_target().cloned() else {
            return;
        };
        match tx.reveal_path(&path) {
            Ok(()) => self.dismiss_status_toast(),
            Err(_) => {
                self.toast_reveal_path = None;
                self.status_toast = Some("This file cannot be revealed".to_string());
            }
        }
    }

    /// The target of the toast on screen, when it was shown by [`Self::toast_with_undo`].
    pub fn toast_undo_target(&self) -> Option<ToastUndo> {
        let (text, target) = self.toast_undo.as_ref()?;
        (self.status_toast.as_deref() == Some(text.as_str())).then_some(*target)
    }

    /// The toast's Undo pill: undoes what the toast reports (an assistant change set, a deleted
    /// thread), otherwise the last desktop edit.
    pub fn undo_from_toast(&mut self) {
        match self.toast_undo_target() {
            Some(ToastUndo::AssistantChange(_)) => crate::assistant::undo_last_change(self),
            Some(ToastUndo::DeletedThread) => crate::assistant::restore_deleted_thread(self),
            None => {
                self.undo_last_edit();
            }
        }
    }

    /// Pops up the header's live column-count badge: it stays while the slider is dragged and
    /// for [`ZOOM_BADGE_HOLD_S`] after the last change (timed from the next poll, since the
    /// poll clock can be stale when an input handler runs).
    pub fn show_zoom_badge(&mut self) {
        self.zoom_badge_until_s = Some(f64::INFINITY);
    }

    /// Whether a transient toast or the zoom badge is waiting to auto-dismiss, so the poll
    /// loop keeps waking until it does.
    pub fn has_pending_auto_dismiss(&self) -> bool {
        self.zoom_badge_until_s.is_some()
            || self.viewer_tap.is_waiting()
            || self.pending_random_image.is_some()
            || (self.status_toast.is_some() && self.status_toast_filter.is_none())
            || self.library_job.is_some()
            || self.snapshot_job.is_some()
            || self.backup.has_pending_job()
            || self.plugin_install_job.is_some()
            || self.plugin_store_ui.busy_job.is_some()
            || self.eagle_sync_job.is_some()
            || self.login_item_job.is_some()
    }

    /// True when the user enabled Read-Only Mode to guard against accidental library writes.
    pub fn is_read_only(&self) -> bool {
        self.prefs.read_only_mode
    }

    /// What a caller that cannot show a toast (an MCP or app-control request) answers while an
    /// Action's worker is writing: the cause, never "Read-only mode".
    pub const ACTION_RUNNING_ERROR: &'static str =
        "An Action is running; try again when it finishes";

    /// Whether a big Action (or Undo / Redo) is writing on a worker thread right now. Item edits
    /// from the UI are refused meanwhile ([`Self::reject_if_item_edit_blocked`]): they would be
    /// overwritten by, or reordered around, the worker's own writes and its single undo step.
    /// Automated work (imports, auto-tag results) waits for it instead and is retried.
    pub fn action_worker_busy(&self) -> bool {
        self.actions.worker_in_flight
    }

    /// While [`Self::action_worker_busy`], sets the "An Action is running" toast and returns
    /// `true` so the caller aborts its item edit.
    pub fn reject_if_action_worker_busy(&mut self) -> bool {
        if !self.actions.worker_in_flight {
            return false;
        }
        self.status_toast_filter = None;
        self.status_toast = Some(if self.actions.run_label.is_empty() {
            Self::ACTION_RUNNING_ERROR.to_string()
        } else {
            format!(
                "An Action is running ({}); try again when it finishes",
                self.actions.run_label
            )
        });
        true
    }

    /// The text of the refusal [`Self::reject_if_item_edit_blocked`] just gave, for callers that
    /// answer a request instead of a toast: the Action-run cause when that is why, else
    /// `read_only_text`.
    pub fn write_refusal_error(&self, read_only_text: &str) -> String {
        if self.actions.worker_in_flight {
            Self::ACTION_RUNNING_ERROR.to_string()
        } else {
            read_only_text.to_string()
        }
    }

    /// When Read-Only Mode is active, sets an informative toast and returns `true` so callers
    /// abort the write cleanly. Says nothing about a running Action: use
    /// [`Self::reject_if_item_edit_blocked`] for an interactive item edit.
    pub fn reject_if_read_only(&mut self, action: &str) -> bool {
        if !self.prefs.read_only_mode {
            return false;
        }
        self.status_toast_filter = None;
        self.status_toast = Some(format!("Read-only mode is on — cannot {action}"));
        true
    }

    /// The guard of every interactive item edit (rating, tags, rename, trash, folder
    /// membership…): refused while an Action's worker may be writing the same items, and in
    /// Read-Only Mode. Import requests wait for the run and retry.
    pub fn reject_if_item_edit_blocked(&mut self, action: &str) -> bool {
        self.reject_if_action_worker_busy() || self.reject_if_read_only(action)
    }

    /// Toggles Read-Only Mode, persists the preference, and announces the new state.
    pub fn toggle_read_only_mode(&mut self) {
        let enabling = !self.prefs.read_only_mode;
        if enabling && !self.flush_dirty_boards_save() {
            // Preserve the failure toast from `flush_dirty_boards_save` and keep writes unlocked
            // so pending moodboard edits are not trapped in memory.
            return;
        }
        if enabling && let Some(lib) = &self.live_library {
            // Flush any dirty SigLIP2 embeddings BEFORE locking writes.
            let _ = lib.flush_siglip2_index();
        }
        self.prefs.read_only_mode = enabling;
        if let Some(lib) = &self.live_library {
            lib.set_read_only_mode(self.prefs.read_only_mode);
        }
        self.save_prefs();
        if self.prefs.read_only_mode {
            // No database write may follow: stop the running sync too, not only the watcher.
            self.cancel_active_board_drag();
            self.cancel_board_crop();
            self.cancel_originals();
            self.auto_import.cancel_batch();
            self.cancel_eagle_sync();
        }
        self.sync_eagle_watcher();
        if !self.prefs.read_only_mode {
            // Whatever Eagle changed while writes were locked.
            self.auto_sync_eagle_on_launch();
            #[cfg(not(test))]
            if let Some(lib) = &self.live_library {
                LiveLibrary::spawn_exif_backfill(lib);
            }
            self.spawn_ocr_backfill_if_allowed();
            self.spawn_siglip2_backfill_if_allowed();
        }
        self.status_toast_filter = None;
        self.status_toast = Some(if self.prefs.read_only_mode {
            "Read-only mode enabled — edits are locked".to_string()
        } else {
            "Read-only mode disabled — edits unlocked".to_string()
        });
    }

    /// Stops the running Eagle sync job (if any): its worker sees the token between chunks and
    /// writes nothing further; its result is dropped.
    pub fn cancel_eagle_sync(&mut self) {
        self.eagle_sync_cancel.store(true, Ordering::Release);
        if let Some(handle) = self.eagle_sync_handle.take() {
            handle.cancel_and_detach();
        }
        self.eagle_sync_job = None;
        self.eagle_sync_auto = false;
    }

    /// Whether the open library was adopted from an Eagle `.library` (it has a `library_root`),
    /// so there is something to sync from.
    pub fn has_adopted_eagle_library(&self) -> bool {
        self.live_library
            .as_ref()
            .is_some_and(|lib| lib.library_root.is_some())
    }

    /// Syncs newly added or edited items from the adopted Eagle library in the background
    /// (Sync from another app in the tray, library switcher, Settings and command palette).
    pub fn request_eagle_sync(&mut self) {
        self.start_eagle_sync(run_eagle_sync, false);
    }

    /// Launch auto-sync: when `eagle_auto_sync` is on and an adopted Eagle library is open,
    /// syncs quietly (only real changes are announced).
    pub fn auto_sync_eagle_on_launch(&mut self) {
        if self.prefs.eagle_auto_sync && self.has_adopted_eagle_library() && !self.is_read_only() {
            self.start_eagle_sync(run_eagle_launch_sync, true);
        }
    }

    /// Starts `runner` on a worker thread against the open adopted library. Manual requests
    /// explain why nothing started; automatic ones stay silent.
    pub(crate) fn start_eagle_sync(&mut self, runner: EagleSyncRunner, auto: bool) {
        if !auto && self.reject_if_read_only("sync from Eagle") {
            return;
        }
        let Some(lib) = self
            .live_library
            .clone()
            .filter(|lib| lib.library_root.is_some())
        else {
            if !auto {
                self.status_toast_filter = None;
                self.status_toast =
                    Some("Open an adopted Eagle library to sync from Eagle".to_string());
            }
            return;
        };
        if self.eagle_sync_job.is_some() {
            if !auto {
                self.status_toast_filter = None;
                self.status_toast = Some("Already syncing from Eagle…".to_string());
            }
            return;
        }
        if let Some(prev) = self.eagle_sync_handle.take() {
            prev.cancel_and_detach();
        }
        let slot: JobSlot<Result<EagleSyncSummary, String>> = Arc::new(Mutex::new(None));
        self.eagle_sync_job = Some(slot.clone());
        self.eagle_sync_auto = auto;
        let cancel = Arc::new(AtomicBool::new(false));
        self.eagle_sync_cancel = Arc::clone(&cancel);
        let handle_cancel = Arc::clone(&cancel);
        if !auto {
            self.status_toast_filter = None;
            self.status_toast = Some(format!(
                "Syncing from {}…",
                display_library_name(&self.library_name)
            ));
        }
        let waker = self.waker.clone();
        match std::thread::Builder::new()
            .name("suzaku-eagle-sync".to_string())
            .spawn(move || {
                let result = runner(&lib, &cancel);
                drop(lib);
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(result);
                }
                if let Some(waker) = waker {
                    waker();
                }
            }) {
            Ok(thread) => {
                self.eagle_sync_handle = Some(Arc::new(EagleSyncHandle {
                    cancel: handle_cancel,
                    thread: Mutex::new(Some(thread)),
                }));
            }
            Err(e) => {
                self.eagle_sync_job = None;
                if !auto {
                    self.status_toast = Some(format!("Could not start Eagle sync worker ({e})"));
                }
            }
        }
    }

    /// Applies a finished Eagle sync (or live-watcher deliveries): updates folder counts (or
    /// reloads the folder tree when it changed), refreshes the grid, and announces the result.
    /// `true` when something landed.
    pub fn drain_eagle_sync_job(&mut self) -> bool {
        let mut changed_any = false;
        let mut deliveries: Vec<EagleSyncSummary> = Vec::new();
        let mut announce: Option<EagleSyncSummary> = None;

        if let Some(slot) = self.eagle_sync_job.clone()
            && let Some(result) = slot.lock().ok().and_then(|mut g| g.take())
        {
            self.eagle_sync_job = None;
            if let Some(handle) = self.eagle_sync_handle.take() {
                handle.detach_finished();
            }
            let auto = std::mem::take(&mut self.eagle_sync_auto);
            changed_any = true;
            match result {
                Ok(summary) if summary.changed() => {
                    announce = Some(summary.clone());
                    deliveries.push(summary);
                }
                Ok(_) => {
                    if !auto {
                        self.status_toast_filter = None;
                        self.status_toast = Some("Already up to date with Eagle".to_string());
                    }
                }
                Err(e) => {
                    if !auto {
                        self.status_toast_filter = None;
                        self.status_toast = Some(format!("Eagle sync failed: {e}"));
                    }
                }
            }
        }

        let watched: Vec<EagleSyncSummary> = self
            .eagle_watch_inbox
            .lock()
            .ok()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        for mut summary in watched {
            if let Some(total) = summary.announce.take() {
                announce = Some(*total);
            }
            if summary.changed() {
                changed_any = true;
                deliveries.push(summary);
            }
        }

        let eagle_toast_allowed = self
            .prefs
            .notifications
            .allows(crate::prefs_ext::NotifyKind::EagleSync);
        if !deliveries.is_empty() {
            self.apply_eagle_deliveries(&deliveries);
            if let Some(total) = announce.filter(EagleSyncSummary::changed)
                && eagle_toast_allowed
            {
                self.status_toast_filter = None;
                self.status_toast = Some(format_eagle_sync_toast(&total));
            }
        } else if let Some(total) = announce.filter(EagleSyncSummary::changed) {
            // The burst's last delivery carried nothing new beyond the quiet ones before it.
            if eagle_toast_allowed {
                self.status_toast_filter = None;
                self.status_toast = Some(format_eagle_sync_toast(&total));
            }
            changed_any = true;
        }

        changed_any
    }

    /// Applies synced changes without a library-wide reload: a changed folder tree or tag
    /// catalog reloads once; item-only changes just fold the fresh direct counts of the folders
    /// they touched into the sidebar, then the grid and counters refresh.
    fn apply_eagle_deliveries(&mut self, deliveries: &[EagleSyncSummary]) {
        if deliveries
            .iter()
            .any(|d| d.added > 0 || d.updated > 0 || d.structure_changed)
        {
            self.spawn_ocr_backfill_if_allowed();
            self.spawn_siglip2_backfill_if_allowed();
        }
        // Eagle may have edited notes: the tiles' cached ones are stale.
        self.annotations.clear();
        // The sync wrote new or updated presets: read the list again before anything saves
        // the in-memory one over them.
        if deliveries
            .iter()
            .any(|d| d.smart_folders > 0 || d.smart_folder_issues > 0)
        {
            self.load_smart_folders_from_library();
        }
        let reload_tree = deliveries
            .iter()
            .any(|d| d.structure_changed || d.folder_counts.is_none());
        let reload_tags = !reload_tree && deliveries.iter().any(|d| d.tags_changed);
        // The counts the sync computed go in first, then the (off-thread) tree reload is
        // requested with them in its snapshot; they are also kept and re-applied when the tree
        // lands, because the tree may be older than them or not know a new folder yet.
        for d in deliveries {
            for (folder, count) in d.folder_counts.iter().flatten() {
                self.set_direct_count(*folder, *count);
                if reload_tree {
                    self.tree_pending_counts.insert(*folder, *count);
                }
            }
        }
        if reload_tree {
            self.reload_library_metadata_async();
        } else {
            if reload_tags {
                self.reload_tag_catalog_async();
            }
            self.refresh_counts();
        }
        self.refresh_live_query();
    }

    /// Starts or stops the live background watcher on the open adopted Eagle library according
    /// to `eagle_watcher_enabled`, `prefs.eagle_auto_sync` and read-only mode.
    pub fn sync_eagle_watcher(&mut self) {
        let should_run = self.eagle_watcher_enabled
            && self.prefs.eagle_auto_sync
            && !self.is_read_only()
            && self.has_adopted_eagle_library();
        if !should_run {
            self.eagle_watcher = None;
            return;
        }
        if self.eagle_watcher.is_some() {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let inbox = Arc::clone(&self.eagle_watch_inbox);
        let waker = self.waker.clone();
        let on_synced: Arc<dyn Fn(crate::library::eagle_sync::EagleDelivery) + Send + Sync> =
            Arc::new(move |delivery| {
                let mut summary = EagleSyncSummary::from_report(delivery.report);
                summary.folder_counts = delivery.folder_counts;
                summary.announce = delivery
                    .announce
                    .map(|total| Box::new(EagleSyncSummary::from_report(total)));
                if let Ok(mut guard) = inbox.lock() {
                    guard.push(summary);
                }
                if let Some(w) = &waker {
                    w();
                }
            });
        self.eagle_watcher =
            crate::library::eagle_sync::start_eagle_watcher(lib, on_synced).map(Arc::new);
    }

    /// One line describing the live Eagle watcher for Settings: `None` when there is nothing to
    /// say (auto-sync off, or no adopted library). Reads an atomic; never touches the disk.
    pub fn eagle_watcher_status(&self) -> Option<String> {
        use crate::library::eagle_sync::WatcherState;
        if !self.prefs.eagle_auto_sync || !self.has_adopted_eagle_library() {
            return None;
        }
        if self.is_read_only() {
            return Some("Live sync is paused while Read-Only Mode is on.".to_string());
        }
        let text = match self.eagle_watcher.as_ref().map(|w| w.state()) {
            Some(WatcherState::Watching) => "Live sync is watching the source library.",
            Some(WatcherState::Starting) => "Live sync is starting…",
            Some(WatcherState::Recovering) => {
                "Live sync lost the source library (drive away, or the watcher stopped) — \
                 reconnecting and catching up."
            }
            Some(WatcherState::Stopped) | None => "Live sync is not running.",
        };
        Some(text.to_string())
    }

    /// Start at Boot: flips the preference, saves it and (re)registers the login item off the
    /// UI thread.
    pub fn toggle_start_at_boot(&mut self) {
        self.prefs.start_at_boot = !self.prefs.start_at_boot;
        self.save_prefs();
        self.apply_login_item();
        self.sync_tray_menu();
    }

    /// Start Minimized: flips the preference. The login item carries `--minimized` as a launch
    /// argument, so an enabled Start at Boot is registered again with the new arguments.
    pub fn toggle_start_minimized(&mut self) {
        self.prefs.start_minimized = !self.prefs.start_minimized;
        self.save_prefs();
        if self.prefs.start_at_boot {
            self.apply_login_item();
        }
        self.sync_tray_menu();
    }

    /// Keep Running in Background: closing the window hides Suzaku to the tray when on.
    pub fn toggle_keep_running_in_background(&mut self) {
        self.prefs.keep_running_in_background = !self.prefs.keep_running_in_background;
        self.save_prefs();
        self.sync_tray_menu();
    }

    pub fn toggle_eagle_auto_sync(&mut self) {
        self.prefs.eagle_auto_sync = !self.prefs.eagle_auto_sync;
        self.save_prefs();
        if !self.prefs.eagle_auto_sync && self.eagle_sync_auto {
            self.cancel_eagle_sync();
        }
        self.sync_eagle_watcher();
        if self.prefs.eagle_auto_sync {
            self.auto_sync_eagle_on_launch();
        }
    }

    /// Refreshes the native tray menu's checkmarks and items (no-op without a live tray).
    pub fn sync_tray_menu(&self) {
        crate::tray_app::sync_tray_menu(
            &self.prefs,
            self.has_adopted_eagle_library(),
            self.tray_server_status(),
            self.tray_ready_update(),
            self.click_through,
        );
    }

    /// Staged update version exposed to the tray menu, hidden while password-locked.
    pub fn tray_ready_update(&self) -> Option<&str> {
        (!self.is_locked())
            .then(|| self.updates.ready_version())
            .flatten()
    }

    /// The tray's Suzaku Server section, from the last reply of the local server.
    pub fn tray_server_status(&self) -> crate::tray_app::ServerStatus {
        crate::tray_app::ServerStatus {
            reachable: self.pairing_daemon_reachable,
            lan_enabled: self.pairing_lan_enabled,
            has_pairing_link: self.effective_pairing_uri().is_some(),
            locked: self.is_locked(),
        }
    }

    /// Resets the startup retry timer after `spawn_daemon_if_needed` launches the server so the
    /// tray reflects it promptly instead of waiting a full [`SERVER_STATUS_EVERY`] interval.
    pub fn reset_server_status_poll(&mut self) {
        self.server_status_due = None;
        self.server_status_startup_retries = 0;
    }

    /// Whether anything on screen shows the local server's status: the tray icon, or Settings,
    /// whose sidebar shows the MCP status dot on every tab and whose MCP page shows the status
    /// light and tool count. Never while locked.
    pub fn wants_server_status(&self, tray_live: bool) -> bool {
        !self.is_locked() && (tray_live || self.settings_open)
    }

    /// What the MCP settings show: off, checking (no probe has landed yet), on but the
    /// background server is not answering, or live (its MCP endpoint answered `tools/list` on
    /// the last probe).
    pub fn mcp_status(&self) -> McpStatus {
        if !self.prefs.mcp_enabled {
            McpStatus::Off
        } else if !self.mcp_status_probed {
            McpStatus::Checking
        } else if self.pairing_daemon_reachable && self.mcp_tool_count.is_some() {
            McpStatus::Live
        } else {
            McpStatus::NotResponding
        }
    }

    /// Keeps the tray's Suzaku Server section and the MCP status current: while a tray icon or
    /// Settings is up and the app is unlocked, asks the local server for its cached status off
    /// the UI thread. Returns when to poll again (`None` while locked, or without a tray/waker, so headless runs and tests never
    /// probe).
    pub fn poll_server_status(&mut self, now: std::time::Instant) -> Option<std::time::Duration> {
        if !self.wants_server_status(crate::tray_app::tray_is_live()) {
            return None;
        }
        let waker = self.waker.clone()?;
        let interval = if !self.pairing_daemon_reachable
            && self.server_status_startup_retries < SERVER_STATUS_STARTUP_ATTEMPTS
        {
            SERVER_STATUS_STARTUP_RETRY
        } else {
            SERVER_STATUS_EVERY
        };
        if self.server_status_in_flight {
            return Some(interval);
        }
        if let Some(due) = self.server_status_due
            && now < due
        {
            return Some(due - now);
        }
        if !self.pairing_daemon_reachable
            && self.server_status_startup_retries < SERVER_STATUS_STARTUP_ATTEMPTS
        {
            self.server_status_startup_retries += 1;
        }
        let next_interval = if !self.pairing_daemon_reachable
            && self.server_status_startup_retries < SERVER_STATUS_STARTUP_ATTEMPTS
        {
            SERVER_STATUS_STARTUP_RETRY
        } else {
            SERVER_STATUS_EVERY
        };
        self.server_status_due = Some(now + next_interval);
        self.server_status_in_flight = true;
        let generation = self.server_status_gen;
        let inbox = Arc::clone(&self.aux_inbox);
        let spawned = std::thread::Builder::new()
            .name("suzaku-server-status".into())
            .spawn(move || {
                let info = crate::library::fetch_local_daemon_status();
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::ServerStatus { generation, info });
                waker();
            });
        if spawned.is_err() {
            self.server_status_in_flight = false;
        }
        Some(next_interval)
    }

    /// Applies a background status probe. Any explicit pairing request or reply started after the
    /// probe (higher `server_status_gen`) wins, and a transient error on a reachable daemon never
    /// clobbers known-good LAN state. The MCP tool count always follows the probe, errors
    /// included, so a server that stops answering turns the MCP light amber. `true` when
    /// something the UI shows changed.
    fn apply_server_status(
        &mut self,
        generation: u64,
        info: crate::library::DaemonPairingInfo,
    ) -> bool {
        self.server_status_in_flight = false;
        if self.pairing_busy || generation != self.server_status_gen {
            return false;
        }
        // The status probe always asks for the tool list, so its answer (even none) is current.
        let first_probe = !std::mem::replace(&mut self.mcp_status_probed, true);
        let count_changed = self.mcp_tool_count != info.mcp_tool_count;
        self.mcp_tool_count = info.mcp_tool_count;
        if info.daemon_reachable && info.error.is_some() {
            // A hung server, a 401 or a foreign process on the port: keep the known LAN state,
            // but the tool count above already dropped, so the MCP light leaves green.
            return first_probe || count_changed;
        }
        let devices_unchanged = info
            .paired_devices
            .as_ref()
            .is_none_or(|devices| *devices == self.paired_devices);
        let unchanged = !first_probe
            && !count_changed
            && devices_unchanged
            && self.pairing_daemon_reachable == info.daemon_reachable
            && self.pairing_lan_enabled == info.lan_enabled
            && self.pairing_uri == info.pairing_uri
            && self.pairing_urls == info.urls
            && self.pairing_error == info.error;
        if unchanged {
            return false;
        }
        let tool_count = info.mcp_tool_count;
        self.apply_pairing_info(info);
        self.mcp_tool_count = tool_count;
        true
    }

    /// Registers or unregisters the login item for the current preferences on a worker thread;
    /// [`Self::drain_login_item_job`] lands the outcome.
    fn apply_login_item(&mut self) {
        self.login_item_status_note = None;
        let slot: JobSlot<crate::tray_app::LoginItemOutcome> = Arc::new(Mutex::new(None));
        self.login_item_job = Some(slot.clone());
        crate::tray_app::sync_login_item(
            self.prefs.start_at_boot,
            self.prefs.start_minimized,
            self.prefs.daemon_autostart_removed.clone(),
            slot,
            self.waker.clone(),
        );
    }

    /// Reads the real login-item state in the background and corrects `start_at_boot` when the
    /// system disagrees with the saved preference (silently; nothing was requested).
    pub fn reconcile_start_at_boot(&mut self) {
        if self.login_item_job.is_some() {
            return;
        }
        let slot: JobSlot<crate::tray_app::LoginItemOutcome> = Arc::new(Mutex::new(None));
        self.login_item_job = Some(slot.clone());
        crate::tray_app::observe_login_item(
            self.prefs.start_minimized,
            self.prefs.daemon_autostart_removed.clone(),
            slot,
            self.waker.clone(),
        );
    }

    /// Lands a finished login-item registration. A failed or unsupported registration turns
    /// Start at Boot back to what the system really has, so the toggle never lies; one waiting
    /// for approval stays on with a note. `true` when the job finished.
    pub fn drain_login_item_job(&mut self) -> bool {
        let Some(slot) = self.login_item_job.clone() else {
            return false;
        };
        let Some(outcome) = slot.lock().ok().and_then(|mut g| g.take()) else {
            return false;
        };
        self.login_item_job = None;
        let mut prefs_changed = false;
        match &outcome.daemon {
            crate::tray_app::DaemonAutostartChange::Unchanged => {}
            crate::tray_app::DaemonAutostartChange::Removed { command } => {
                self.prefs.daemon_autostart_removed = Some(command.clone());
                prefs_changed = true;
            }
            crate::tray_app::DaemonAutostartChange::Restored => {
                // Written back (or no longer owed): later saves stop carrying the command.
                if let Some(path) = DesktopPreferences::settings_path() {
                    DesktopPreferences::forget_persisted_daemon_autostart(&path);
                }
                prefs_changed |= self.prefs.daemon_autostart_removed.take().is_some();
            }
        }
        if let Some(actual) = outcome.effective_enabled()
            && actual != self.prefs.start_at_boot
        {
            self.prefs.start_at_boot = actual;
            prefs_changed = true;
            self.sync_tray_menu();
        }
        if prefs_changed {
            self.save_prefs();
        }
        self.login_item_status_note = outcome.note();
        if let Some(note) = &self.login_item_status_note {
            self.status_toast_filter = None;
            self.status_toast = Some(note.clone());
        }
        true
    }

    /// Records `path` at the front of `prefs.recent_libraries` (deduplicated, capped at 8).
    pub fn remember_recent_library(&mut self, path: &std::path::Path) {
        let s = path.to_string_lossy().to_string();
        if s.is_empty() {
            return;
        }
        self.prefs.recent_libraries.retain(|p| p != &s);
        self.prefs.recent_libraries.insert(0, s);
        self.prefs.recent_libraries.truncate(8);
        self.save_prefs();
    }

    /// A fresh browsing state for an opened library: `All Items`, justified layout, the
    /// library's saved smart folders. The first live query starts once a waker exists.
    pub fn from_library(
        lib: Arc<LiveLibrary>,
        boot: crate::library::LoadedLibraryBootstrap,
    ) -> DesktopState {
        let mut expanded = HashSet::new();
        if let Some(init_f) = boot.initial_folder {
            expanded.insert(init_f);
        }
        let journal = Arc::new(crate::undo_journal::Journal::open(Arc::clone(&lib)));
        let undo = UndoStack::with_journal(journal, boot.undo_journal);
        let mut state = DesktopState {
            undo,
            dark: true,
            active_view: ActiveView::AllItems,
            active_folder: None,
            layout_mode: LayoutMode::Justified,
            folders: boot.folders,
            sidebar_expanded: expanded,
            folder_meta: boot.folder_meta,
            tag_catalog: boot.tag_catalog,
            tag_groups: boot.tag_groups,
            tag_group_members: boot.tag_group_members,
            tag_parents: boot.tag_parents,
            total_items: boot.total_items,
            recent_count: boot.recent_count,
            unsorted_count: boot.unsorted_count,
            untagged_count: boot.untagged_count,
            favourites_count: boot.favourites_count,
            trash_count: boot.trash_count,
            inspector_open: true,
            library_name: lib.library_name.clone(),
            live_library: Some(lib),
            ..DesktopState::default()
        };
        #[cfg(not(test))]
        if let Some(lib) = &state.live_library {
            LiveLibrary::spawn_palette_key_backfill(lib);
            LiveLibrary::spawn_phash_backfill(lib);
        }
        state.load_smart_folders_from_library();
        state.load_item_edits_from_library();
        state.apply_loaded_boards(boot.boards);
        state
    }

    /// Cycle-safe set of all descendant tag ids strictly below `root`.
    pub fn tag_descendants(&self, root: TagId) -> HashSet<TagId> {
        let mut children: HashMap<TagId, Vec<TagId>> = HashMap::new();
        for (&child, &parent) in &self.tag_parents {
            children.entry(parent).or_default().push(child);
        }
        crate::tree_walk::collect_descendants(root, |cur| {
            children.get(&cur).into_iter().flatten().copied()
        })
    }

    /// `lighting / studio` ancestor path above `id` (empty for root tags). Cycle-safe.
    pub fn tag_ancestor_path(&self, id: TagId) -> String {
        let first_parent = self.tag_parents.get(&id).copied();
        crate::tree_walk::ancestor_path(id, first_parent, |current| {
            self.tag_catalog
                .get(&current)
                .map(|info| (info.name.as_str(), self.tag_parents.get(&current).copied()))
        })
    }

    /// Marks the sidebar tag tree cache dirty after any tag catalog, parent, group, count, or
    /// expand/collapse mutation.
    pub fn touch_tag_tree(&mut self) {
        self.tag_tree_rev = self.tag_tree_rev.wrapping_add(1);
    }

    /// Replaces `tag_recursive_counts` and bumps both `tag_counts_rev` and `tag_tree_rev` when
    /// values changed.
    pub fn set_tag_recursive_counts(&mut self, counts: HashMap<TagId, u32>) {
        if self.tag_recursive_counts != counts {
            self.tag_recursive_counts = counts;
            self.tag_counts_rev = self.tag_counts_rev.wrapping_add(1);
            self.touch_tag_tree();
        }
    }

    /// Clears `tag_recursive_counts` immediately (e.g. on lock) and invalidates caches and any
    /// in-flight background count calculation from an earlier lock state.
    pub fn clear_tag_recursive_counts(&mut self) {
        self.tag_counts_generation = self.tag_counts_generation.wrapping_add(1);
        if !self.tag_recursive_counts.is_empty() {
            self.tag_recursive_counts.clear();
            self.tag_counts_rev = self.tag_counts_rev.wrapping_add(1);
            self.touch_tag_tree();
        }
    }

    /// Toggles expand/collapse state for a parent tag in the sidebar tag tree.
    pub fn toggle_sidebar_tag(&mut self, id: TagId) {
        if !self.sidebar_tags_expanded.remove(&id) {
            self.sidebar_tags_expanded.insert(id);
        }
        self.touch_tag_tree();
    }

    /// Recomputes `tag_recursive_counts` (active, non-locked items per tag including descendants),
    /// off the UI thread on its own `tag_counts_worker` when interactive and inline in tests.
    pub fn refresh_tag_recursive_counts(&mut self) {
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        self.tag_counts_generation = self.tag_counts_generation.wrapping_add(1);
        let generation = self.tag_counts_generation;
        let excluded = self.locked_folder_ids_set();
        let Some(waker) = self.waker.clone() else {
            let counts = lib.tag_recursive_counts(&excluded);
            self.set_tag_recursive_counts(counts);
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        self.tag_counts_worker.submit(move || {
            let counts = lib.tag_recursive_counts(&excluded);
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::TagRecursiveCounts { generation, counts });
            waker();
        });
    }

    /// Filters the library grid by a sidebar tag (recursively including descendant tags by
    /// default, or direct assignments only when `exact` is true).
    pub fn apply_sidebar_tag_filter(&mut self, id: TagId, exact: bool) {
        let Some(name) = self.tag_catalog.get(&id).map(|t| t.name.clone()) else {
            return;
        };
        let pred = if exact {
            phoenix_core::TagPredicate::HasExact(id)
        } else {
            phoenix_core::TagPredicate::Has(id)
        };
        self.push_nav_history();
        self.cancel_board_crop();
        self.reset_folder_unlock_prompt();
        self.active_folder = None;
        self.clear_filter_criteria();
        self.trash_view = false;
        self.untagged_only = false;
        self.unsorted_only = false;
        self.tags_browser_open = false;
        self.active_smart_folder = None;
        self.active_tag_group = None;
        self.active_view = ActiveView::AllItems;
        self.filter.tags = vec![pred];
        self.reset_scroll();
        self.refresh_live_query();
        self.status_toast = Some(if exact {
            format!("Filtering exact tag “{name}”")
        } else {
            format!("Filtering tag “{name}”")
        });
        self.status_toast_filter = Some(ToastFilterLink::Tag(id));
    }

    /// Excludes a sidebar tag (and its descendants unless `exact` is true) from the active grid.
    pub fn exclude_sidebar_tag_filter(&mut self, id: TagId, exact: bool) {
        let Some(name) = self.tag_catalog.get(&id).map(|t| t.name.clone()) else {
            return;
        };
        self.push_nav_history();
        let pred = if exact {
            phoenix_core::TagPredicate::NotExact(id)
        } else {
            phoenix_core::TagPredicate::Not(id)
        };
        self.filter.tags = std::mem::take(&mut self.filter.tags)
            .into_iter()
            .filter_map(|p| match p {
                phoenix_core::TagPredicate::Has(t)
                | phoenix_core::TagPredicate::HasExact(t)
                | phoenix_core::TagPredicate::Not(t)
                | phoenix_core::TagPredicate::NotExact(t)
                    if t == id =>
                {
                    None
                }
                phoenix_core::TagPredicate::AnyOf(mut list) => {
                    list.retain(|&t| t != id);
                    match list.len() {
                        0 => None,
                        1 => Some(phoenix_core::TagPredicate::Has(list[0])),
                        _ => Some(phoenix_core::TagPredicate::AnyOf(list)),
                    }
                }
                phoenix_core::TagPredicate::AllOf(mut list) => {
                    list.retain(|&t| t != id);
                    match list.len() {
                        0 => None,
                        1 => Some(phoenix_core::TagPredicate::Has(list[0])),
                        _ => Some(phoenix_core::TagPredicate::AllOf(list)),
                    }
                }
                other => Some(other),
            })
            .collect();
        self.filter.tags.push(pred);
        self.cancel_board_crop();
        self.tags_browser_open = false;
        self.active_view = ActiveView::AllItems;
        self.reset_scroll();
        self.refresh_live_query();
        self.status_toast = Some(if exact {
            format!("Excluding exact tag “{name}”")
        } else {
            format!("Excluding tag “{name}”")
        });
        self.status_toast_filter = Some(ToastFilterLink::Tag(id));
    }

    /// Starts switching to the Suzaku database at `db_path`: it opens (and migrates, and
    /// bootstraps) on the library-open worker while the "Preparing library…" card is up, and
    /// [`Self::drain_library_open`] then makes it the active library through
    /// [`Self::install_library`]: everything keyed by item, folder or tag id (selection,
    /// filters, caches, undo, history) starts over, while preferences and the window's pane
    /// layout carry across. Read-Only Mode stays as it was. The UI thread never opens a
    /// database: an open can wait behind another process's lock or migration for minutes. The
    /// current library stays open (and the card offers a way back) when the open fails.
    pub fn begin_library_switch(&mut self, db_path: PathBuf) {
        // A switch (or the launch open) is already running or failed: aim it elsewhere.
        if self.library_is_opening() {
            self.retarget_library_open(db_path);
            return;
        }
        // The library that is already open: nothing to switch (a second copy would wipe its
        // undo history and selection).
        if self.is_active_library_request(&db_path) {
            self.library_switcher_open = false;
            return;
        }
        // Whatever the old window toasted is not this switch's; the card shows only its own
        // notes.
        self.status_toast = None;
        self.status_toast_filter = None;
        self.toast_reveal_path = None;
        self.library_switcher_open = false;
        self.cancel_originals();
        self.export_cancel.store(true, Ordering::Release);
        self.cancel_active_board_drag();
        self.cancel_board_crop();
        self.cancel_board_export();
        self.auto_import.cancel_batch();
        self.library_preparing = Some(crate::library_launch::LibraryPreparing::switching_to(
            db_path,
        ));
        self.begin_library_open();
    }

    /// Swaps in `lib` (see [`Self::begin_library_switch`]) and starts its first query.
    pub fn install_library(
        &mut self,
        lib: Arc<LiveLibrary>,
        boot: crate::library::LoadedLibraryBootstrap,
    ) {
        self.flush_dirty_boards_save();
        self.clear_ai_confirmations();
        self.board_meta_generation.fetch_add(1, Ordering::SeqCst);
        self.board_hydration_req.fetch_add(1, Ordering::SeqCst);
        self.cancel_originals();
        self.export_cancel.store(true, Ordering::Release);
        self.cancel_active_board_drag();
        self.cancel_board_crop();
        self.cancel_board_export();
        self.auto_import.cancel_batch();
        // Process-wide: the generation plugin hooks compare against (see its doc).
        LIBRARY_GENERATION.fetch_add(1, Ordering::SeqCst);
        self.invalidate_multi_meta();
        crate::inspector::invalidate_multi_tags();
        crate::inspector::stop_inspector_video_player();
        crate::viewer::edit::clear_grayscale_cache();
        crate::viewer::clear_font_preview_cache();
        crate::bookmark_preview::clear_cache();
        self.viewer_font_sample_edit = TextEdit::default();
        self.reset_viewer_model3d_state();
        // Queued decodes and in-flight queries belong to the old library.
        assets::bump_decode_generation();
        // Interrupts the old library's in-flight query (its generation no longer matches),
        // pauses & flushes its SigLIP2 embedding sidecar, and invalidates stale semantic searches.
        self.query_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(old_lib) = &self.live_library {
            old_lib.interrupt_running_query();
            old_lib.set_siglip2_paused(true);
            let _ = old_lib.flush_siglip2_index();
        }
        let next_semantic_gen = {
            let mut shared = self.ai_rt.lock();
            shared.siglip2.pending_semantic.clear();
            shared
                .siglip2
                .semantic_generation
                .fetch_add(1, Ordering::SeqCst)
                + 1
        };
        let fresh = DesktopState::from_library(lib, boot);
        let old = std::mem::replace(self, fresh);
        // The Actions of the new state continue the old state's identity with the next epoch:
        // runs and Undo jobs that were started for the previous library are recognised as
        // belonging to one that was switched away from (and reported as such).
        // Dropping the old tag review disconnects its worker.
        self.actions.owner = old.actions.owner;
        self.actions.library_epoch = old.actions.library_epoch + 1;
        self.apply_loaded_prefs(old.prefs.clone());
        if old.click_through || crate::window_pin::is_click_through() {
            let res = crate::window_pin::apply_click_through(false);
            if matches!(res, crate::window_pin::OverlayApplyResult::Failed(_)) {
                self.click_through = true;
            }
            self.sync_tray_menu();
        }
        // The first asynchronous library open and subsequent switches both replace this
        // state. Keep the process-wide update schedule, download and cancellation control.
        self.updates = old.updates;
        old.folder_scrub.clear_all();
        crate::funscript::ui::clear_standalone_preview_cache();
        crate::funscript::automatch::on_library_switched(
            self.live_library.as_ref().map(|l| l.db_path.clone()),
        );
        if let Some(waker) = old.waker.clone() {
            self.scrub.set_waker(waker.clone());
            self.folder_scrub.set_waker(waker.clone());
            self.waker = Some(waker);
        }
        self.wire_catalog_recheck();
        self.sidebar_width = old.sidebar_width;
        self.sidebar_collapsed = old.sidebar_collapsed;
        self.inspector_open = old.inspector_open;
        self.inspector_width = old.inspector_width;
        self.viewer_pane_open = old.viewer_pane_open;
        self.viewer_pane_width = old.viewer_pane_width;
        self.assistant_open = old.assistant_open;
        self.assistant_width = old.assistant_width;
        self.layout_mode = old.layout_mode;
        self.grid_columns = old.grid_columns;
        self.grid_columns_manual = old.grid_columns_manual;
        self.thumb_scale = old.thumb_scale;
        self.viewer_clock_s = old.viewer_clock_s;
        self.settings_open = old.settings_open;
        self.settings_tab = old.settings_tab;
        self.settings_language_open = old.settings_language_open;
        if self.settings_tab == SettingsTab::AutoFiling {
            self.reload_auto_filing_rules();
        } else if self.settings_tab == SettingsTab::Backup {
            self.refresh_backups();
        }
        self.plugin_install_edit = old.plugin_install_edit;
        self.plugin_install_job = old.plugin_install_job;
        self.plugin_store_ui = old.plugin_store_ui;
        self.plugin_folder_job = old.plugin_folder_job;
        self.plugin_starting = old.plugin_starting;
        self.plugin_scan = old.plugin_scan;
        // The password lock and a running login-item job belong to the app, not the library:
        // a library that finishes opening behind the lock screen must not unlock the window.
        self.lock = old.lock;
        self.login_item_job = old.login_item_job;
        self.ai_import_slot = old.ai_import_slot;
        // Downloads, the local server and key store belong to the app, not the library.
        self.ai_rt = old.ai_rt;
        self.ai_ui = old.ai_ui;
        self.semantic_query_generation = next_semantic_gen;
        self.assistant_rt = old.assistant_rt;
        // UI-thread caches (sidebar rows, dialog pickers, tag browser) key on these counters:
        // move them past the old library's values so no cached row from it survives.
        self.folder_tree_revision = old.folder_tree_revision + 1;
        self.folder_data_revision = old.folder_data_revision + 1;
        self.tags_browser_rev = old.tags_browser_rev + 1;
        self.tag_counts_rev = old.tag_counts_rev + 1;
        self.tag_counts_generation = old.tag_counts_generation.wrapping_add(1);
        self.tag_tree_rev = old.tag_tree_rev + 1;
        if self.waker.is_some() {
            self.refresh_tag_recursive_counts();
        }
        self.last_decode_epoch = old.last_decode_epoch;
        self.last_grayscale_epoch = old.last_grayscale_epoch;
        self.last_detached_grayscale_epoch = old.last_detached_grayscale_epoch;
        self.last_font_preview_epoch = old.last_font_preview_epoch;
        self.last_detached_font_preview_epoch = old.last_detached_font_preview_epoch;
        self.last_model3d_preview_epoch = old.last_model3d_preview_epoch;
        self.last_detached_model3d_preview_epoch = old.last_detached_model3d_preview_epoch;
        self.last_bookmark_preview_epoch = old.last_bookmark_preview_epoch;
        self.last_detached_bookmark_preview_epoch = old.last_detached_bookmark_preview_epoch;
        self.last_funscript_preview_epoch = old.last_funscript_preview_epoch;
        self.last_detached_funscript_preview_epoch = old.last_detached_funscript_preview_epoch;
        self.eagle_watcher_enabled = old.eagle_watcher_enabled;
        // The previous library's watcher and any running sync stop (both without waiting)
        // before the newly installed library gets its own.
        old.eagle_sync_cancel.store(true, Ordering::Release);
        if let Some(handle) = &old.eagle_sync_handle {
            handle.cancel_and_detach();
        }
        drop(old.eagle_sync_handle);
        drop(old.eagle_watcher);
        self.sync_eagle_watcher();
        if old.announce_smart_folder_import.is_some()
            && old.announce_smart_folder_import.as_ref()
                == self.live_library.as_ref().map(|l| &l.db_path)
            && let Some(text) = self.smart_folder_import_summary()
        {
            self.status_toast_filter = None;
            self.status_toast = Some(text);
        }
        // Catch up on whatever Eagle changed while this library was not open.
        self.auto_sync_eagle_on_launch();
        if self.waker.is_some() {
            self.refresh_ai_disk();
            self.refresh_live_query();
        }
    }

    /// Lets the open library's held catalog release itself (see
    /// `LiveLibrary::enable_catalog_recheck`): the re-check runs on a helper thread and wakes the
    /// UI afterwards through the window waker.
    pub fn wire_catalog_recheck(&self) {
        if let Some(lib) = &self.live_library {
            let waker = self
                .waker
                .clone()
                .map(|w| Arc::new(move || w()) as Arc<dyn Fn() + Send + Sync>);
            LiveLibrary::enable_catalog_recheck(lib, waker);
        }
    }

    /// Opens whatever the user picked as a library: a Suzaku `.db` / `.sqlite` file switches at
    /// once; an Eagle `.library` folder opens its adopted database, or adopts it first.
    pub fn open_library_path(&mut self, path: PathBuf) {
        // After a failed launch open: the same off-thread open, aimed at the new database.
        if self.library_is_opening() && !path.is_dir() {
            self.retarget_library_open(path);
            return;
        }
        if path.is_dir() {
            self.adopt_eagle_library(path);
            return;
        }
        self.begin_library_switch(path);
    }

    /// Opens the Suzaku database adopted from the Eagle library at `root`, adopting it first
    /// (off the UI thread, through the sibling `phoenix-cli`) when none exists yet. The Eagle
    /// library is only read here; Suzaku's data goes into its `suzaku/` folder.
    pub fn adopt_eagle_library(&mut self, root: PathBuf) {
        if !phoenix_eagle::EagleScanner::is_valid_library(&root) {
            self.status_toast_filter = None;
            self.status_toast = Some(format!(
                "Not an Eagle library (needs metadata.json and images/): {}",
                root.display()
            ));
            return;
        }
        let mut candidates: Vec<PathBuf> = self
            .prefs
            .recent_libraries
            .iter()
            .map(PathBuf::from)
            .collect();
        if let Some(default) = LiveLibrary::default_db_path() {
            candidates.push(default);
        }
        if let Some(own) =
            adopted_db_for(&root, Self::libraries_dir().as_deref()).filter(|p| p.is_file())
        {
            candidates.insert(0, own);
        }
        if let Some(target) = find_db_with_library_root(&root, &candidates) {
            self.open_library_path(target);
            return;
        }
        if self.reject_if_read_only("adopt a new library") {
            return;
        }
        if self.library_job.is_some() {
            self.status_toast = Some("An Eagle library is already being adopted".to_string());
            return;
        }
        let Some(target) = adopted_db_for(&root, Self::libraries_dir().as_deref()) else {
            self.status_toast = Some("No Suzaku data folder to adopt into".to_string());
            return;
        };
        let libraries_dir = Self::libraries_dir();
        let Some(cli) = sibling_cli_path() else {
            self.status_toast_filter = None;
            self.status_toast = Some(format!(
                "Adopting needs suzaku-cli next to Suzaku — run: suzaku-cli --db \"{}\" adopt \"{}\"",
                target.display(),
                root.display()
            ));
            return;
        };
        let slot: JobSlot<Result<PathBuf, String>> = Arc::new(Mutex::new(None));
        self.library_job = Some(slot.clone());
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        self.status_toast_filter = None;
        self.status_toast = Some(format!("Adopting {name}…"));
        let waker = self.waker.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("suzaku-adopt".to_string())
            .spawn(move || {
                let result = adopt_or_find(&cli, &root, libraries_dir.as_deref(), target);
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(result);
                }
                if let Some(waker) = waker {
                    waker();
                }
            })
        {
            self.library_job = None;
            self.status_toast = Some(format!("Could not start library adoption worker ({e})"));
        }
    }

    /// Applies a finished background library job (an adoption): switches to the new database
    /// or reports why it failed. `true` when something changed.
    pub fn drain_library_job(&mut self) -> bool {
        let Some(slot) = self.library_job.clone() else {
            return false;
        };
        let Some(result) = slot.lock().ok().and_then(|mut g| g.take()) else {
            return false;
        };
        self.library_job = None;
        match result {
            Ok(db_path) => {
                self.announce_smart_folder_import = Some(db_path.clone());
                // `open_library_path` retargets the off-thread launch open while the
                // "Preparing library…" card is up (an adopt started from its failed state), so
                // the daemon start and the files dropped meanwhile are kept.
                self.open_library_path(db_path);
            }
            Err(e) => {
                self.status_toast_filter = None;
                self.status_toast = Some(format!("Adopt failed: {e}"));
            }
        }
        true
    }

    /// `<data_dir>/libraries/`, where adopted Eagle libraries get their own Suzaku database.
    fn libraries_dir() -> Option<PathBuf> {
        #[cfg(test)]
        {
            None
        }
        #[cfg(not(test))]
        {
            LiveLibrary::user_dir().map(|dir| dir.join("libraries"))
        }
    }

    /// Asks for the live database to move into the library (`in_library`) or onto this
    /// computer's own disk; it happens the next time Suzaku starts, before anything opens the
    /// database (see `phoenix_db::layout`).
    pub fn request_db_location(&mut self, in_library: bool) {
        if self.reject_if_read_only("change database storage") {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let (Some(root), Some(user)) = (lib.library_root.clone(), LiveLibrary::user_dir()) else {
            return;
        };
        let target = if in_library {
            None
        } else {
            let Some(db) = adopted_db_for(&root, Self::libraries_dir().as_deref()) else {
                self.status_toast =
                    Some("No local data folder to keep the database in".to_string());
                return;
            };
            db.parent().map(std::path::Path::to_path_buf)
        };
        self.status_toast_filter = None;
        self.status_toast = Some(match phoenix_db::layout::set_pending_db_location(&user, &root, target) {
            Ok(()) => "The database moves the next time Suzaku starts. Quit Suzaku and its background server first.".to_string(),
            Err(e) => format!("Could not save the choice ({e})"),
        });
    }

    /// The path of the active library's database, if one is open.
    pub fn active_library_path(&self) -> Option<PathBuf> {
        self.live_library.as_ref().map(|lib| lib.db_path.clone())
    }

    /// Clears the top-center toast if it is linked to `link` (keeps toast & filter chip symmetric).
    pub fn clear_matching_toast_filter(&mut self, link: ToastFilterLink) {
        if self.status_toast_filter == Some(link) {
            self.status_toast = None;
            self.status_toast_filter = None;
        }
    }

    /// Clamps `viewer_pane_width` so the docked Viewer sidebar never crushes the grid below 340 pt.
    pub fn clamp_viewer_pane_width(&mut self, window_w: f32) {
        let other = if self.sidebar_collapsed {
            0.0
        } else {
            self.sidebar_width + 4.0
        } + if self.inspector_open {
            self.inspector_width + 9.0
        } else {
            0.0
        } + if self.assistant_open {
            self.assistant_width + 9.0
        } else {
            0.0
        };
        let max_w = (window_w - other - 340.0).clamp(320.0, 720.0);
        self.viewer_pane_width = self.viewer_pane_width.clamp(320.0, max_w);
    }

    /// True when any viewer surface is active (full lightbox, docked sidebar, or detached window).
    pub fn any_viewer_open(&self) -> bool {
        self.viewer_open || self.viewer_pane_open || self.viewer_detached
    }

    /// Returns the active key chord for `action` (user override or built-in default).
    pub fn shortcut_for(&self, action: ShortcutAction) -> KeyChord {
        self.prefs
            .shortcuts
            .get(&action)
            .cloned()
            .unwrap_or_else(|| action.default_chord())
    }

    /// True when `event` matches the user's configured chord for `action`.
    pub fn matches_shortcut(&self, action: ShortcutAction, event: &rune::KeyEvent) -> bool {
        self.shortcut_for(action).matches(event)
    }

    /// Rebinds `action` to `chord`, swapping with any conflicting action (default OR custom) so
    /// no shortcut is silently shadowed, and refusing fixed core navigation/rating keys.
    pub fn bind_shortcut(&mut self, action: ShortcutAction, chord: KeyChord) {
        if is_reserved_fixed_shortcut(&chord) {
            self.capturing_shortcut = None;
            self.status_toast_filter = None;
            self.status_toast = Some(format!(
                "{} is reserved for core navigation/rating — choose another key",
                chord.display_label()
            ));
            return;
        }
        // Fixed window chords and saved Actions' shortcuts are not swappable: refuse them.
        // (Another rebindable shortcut still swaps, below.)
        if let Some(owner) = self.chord_owner(&chord, Some(action), None)
            && !matches!(owner, crate::shortcut_registry::ChordOwner::Shortcut(_))
        {
            self.capturing_shortcut = None;
            self.status_toast_filter = None;
            self.status_toast = Some(format!(
                "{} is already used by {} — choose another key",
                chord.display_label(),
                owner.describe()
            ));
            return;
        }
        let previous = self.shortcut_for(action);
        let conflict = ShortcutAction::ALL
            .iter()
            .copied()
            .find(|&other| other != action && self.shortcut_for(other) == chord);
        if let Some(other) = conflict {
            if previous == other.default_chord() {
                self.prefs.shortcuts.remove(&other);
            } else {
                self.prefs.shortcuts.insert(other, previous.clone());
            }
        }
        if chord == action.default_chord() {
            self.prefs.shortcuts.remove(&action);
        } else {
            self.prefs.shortcuts.insert(action, chord.clone());
        }
        self.capturing_shortcut = None;
        self.save_prefs();
        self.status_toast_filter = None;
        let mut message = if let Some(other) = conflict {
            format!(
                "Bound “{}” to {} (swapped “{}” → {})",
                action.label(),
                chord.display_label(),
                other.label(),
                previous.display_label()
            )
        } else {
            format!("Bound “{}” to {}", action.label(), chord.display_label())
        };
        if self.prefs.shortcuts.contains_key(&action) && crate::viewer::video_chord(&chord) {
            message.push_str(". This binding takes priority over video playback.");
        }
        self.status_toast = Some(message);
    }

    pub fn reset_shortcut(&mut self, action: ShortcutAction) {
        self.bind_shortcut(action, action.default_chord());
    }

    pub fn reset_all_shortcuts(&mut self) {
        self.capturing_shortcut = None;
        // A saved Action may have claimed a default freed by an earlier rebind.
        // Refuse the whole reset before changing any shortcut in that case.
        for &action in ShortcutAction::ALL {
            let chord = action.default_chord();
            if let Some(crate::shortcut_registry::ChordOwner::Action { name, .. }) =
                self.chord_owner(&chord, Some(action), None)
            {
                self.status_toast_filter = None;
                self.status_toast = Some(format!(
                    "Change the shortcut for “{name}” before resetting {}",
                    chord.display_label()
                ));
                return;
            }
        }
        self.prefs.shortcuts.clear();
        self.save_prefs();
        self.status_toast_filter = None;
        self.status_toast = Some("Reset all keyboard shortcuts to defaults".to_string());
    }

    /// Asks the local daemon for its mobile pairing status (off the UI thread) and opens the modal.
    pub fn open_pairing_modal(&mut self) {
        self.pairing_modal_open = true;
        self.pairing_busy = true;
        self.pairing_error = None;
        self.paired_device_confirm_revoke = None;
        self.server_status_gen = self.server_status_gen.wrapping_add(1);
        let Some(waker) = self.waker.clone() else {
            let info = crate::library::fetch_local_daemon_pairing_info();
            self.apply_pairing_info(info);
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        std::thread::Builder::new()
            .name("suzaku-pairing".into())
            .spawn(move || {
                let info = crate::library::fetch_local_daemon_pairing_info();
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::Pairing(info));
                waker();
            })
            .ok();
    }

    /// Closes the Pair Mobile modal without disturbing Settings underneath, and refreshes the
    /// paired devices list if Settings is open so a newly paired phone appears immediately.
    pub fn close_pairing_modal(&mut self) {
        self.pairing_modal_open = false;
        if self.settings_open {
            self.refresh_paired_devices();
        }
    }

    /// Asks the local daemon for the paired mobile devices list off the UI thread.
    /// No-op without a window waker (headless runs / unit tests).
    pub fn refresh_paired_devices(&mut self) {
        let Some(waker) = self.waker.clone() else {
            return;
        };
        self.paired_devices_gen = self.paired_devices_gen.wrapping_add(1);
        let generation = self.paired_devices_gen;
        self.paired_devices_loading = true;
        self.paired_devices_error = None;
        let inbox = Arc::clone(&self.aux_inbox);
        let spawned = std::thread::Builder::new()
            .name("suzaku-paired-devices".into())
            .spawn(move || {
                let result = crate::library::fetch_local_daemon_paired_devices();
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::PairedDevices { generation, result });
                waker();
            });
        if spawned.is_err() {
            self.paired_devices_loading = false;
        }
    }

    pub fn apply_paired_devices(
        &mut self,
        generation: u64,
        result: Result<Vec<crate::library::PairedDeviceInfo>, String>,
    ) -> bool {
        if self.paired_device_revoking.is_some() || generation != self.paired_devices_gen {
            return false;
        }
        self.paired_devices_loading = false;
        match result {
            Ok(devices) => {
                let changed = self.paired_devices != devices || self.paired_devices_error.is_some();
                self.paired_devices = devices;
                self.paired_devices_error = None;
                if let Some(target) = self.paired_device_confirm_revoke.as_deref()
                    && !self.paired_devices.iter().any(|d| d.id == target)
                {
                    self.paired_device_confirm_revoke = None;
                }
                changed
            }
            Err(err) => {
                let changed = self.paired_devices_error.as_deref() != Some(err.as_str());
                self.paired_devices_error = Some(err);
                changed
            }
        }
    }

    /// Revokes a paired mobile device via the local daemon (`POST /api/server/devices/revoke`).
    pub fn revoke_paired_device(&mut self, id: &str) {
        if self.paired_device_revoking.is_some() {
            return;
        }
        let id_owned = id.to_string();
        let name = self
            .paired_devices
            .iter()
            .find(|d| d.id == id_owned)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "device".to_string());
        self.paired_device_confirm_revoke = None;
        self.paired_device_revoking = Some(id_owned.clone());
        self.paired_devices_error = None;
        self.paired_devices_gen = self.paired_devices_gen.wrapping_add(1);
        self.server_status_gen = self.server_status_gen.wrapping_add(1);
        let Some(waker) = self.waker.clone() else {
            let result = crate::library::revoke_local_daemon_paired_device(&id_owned);
            self.apply_paired_device_revoked(&id_owned, &name, result);
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        let spawned = std::thread::Builder::new()
            .name("suzaku-revoke-device".into())
            .spawn(move || {
                let result = crate::library::revoke_local_daemon_paired_device(&id_owned);
                inbox.lock().unwrap_or_else(|e| e.into_inner()).push(
                    AuxDelivery::PairedDeviceRevoked {
                        id: id_owned,
                        name,
                        result,
                    },
                );
                waker();
            });
        if spawned.is_err() {
            self.paired_device_revoking = None;
        }
    }

    pub fn apply_paired_device_revoked(
        &mut self,
        id: &str,
        name: &str,
        result: Result<Vec<crate::library::PairedDeviceInfo>, String>,
    ) {
        if self.paired_device_revoking.as_deref() == Some(id) {
            self.paired_device_revoking = None;
        }
        self.paired_devices_gen = self.paired_devices_gen.wrapping_add(1);
        self.paired_devices_loading = false;
        match result {
            Ok(devices) => {
                self.paired_devices = devices;
                self.paired_devices_error = None;
                self.paired_device_confirm_revoke = None;
                self.status_toast = Some(format!("Revoked paired device “{name}”"));
            }
            Err(err) => {
                self.paired_devices_error = Some(err.clone());
                self.status_toast = Some(err);
            }
        }
    }

    /// Toggles LAN access directly on the local `phoenixd` daemon right from the pairing modal!
    pub fn toggle_pairing_lan(&mut self, enabled: bool) {
        self.pairing_busy = true;
        self.pairing_error = None;
        self.server_status_gen = self.server_status_gen.wrapping_add(1);
        let Some(waker) = self.waker.clone() else {
            let info = crate::library::set_local_daemon_lan(enabled);
            self.apply_pairing_info(info);
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        std::thread::Builder::new()
            .name("suzaku-pairing-lan".into())
            .spawn(move || {
                let info = crate::library::set_local_daemon_lan(enabled);
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::Pairing(info));
                waker();
            })
            .ok();
    }

    /// Replaces the built-in smart folders with the list persisted in the library, if any.
    pub fn load_smart_folders_from_library(&mut self) {
        if let Some(saved) = self
            .live_library
            .as_ref()
            .and_then(|lib| lib.load_smart_folders())
        {
            self.smart_folders = saved;
        }
        let notes = self
            .live_library
            .as_ref()
            .map(|lib| lib.load_smart_folder_notes())
            .unwrap_or_default();
        self.smart_folder_notes = notes.per_preset;
        self.smart_folder_skipped = notes.skipped;
        self.remember_saved_smart_folders();
    }

    fn remember_saved_smart_folders(&mut self) {
        self.smart_folders_rev = self.smart_folders_rev.wrapping_add(1);
        self.smart_folders_known = self
            .smart_folders
            .iter()
            .map(|p| (p.id.clone(), p.to_json()))
            .collect();
    }

    /// "Imported 3 Eagle Smart Folders · 2 rules not translated · 1 not imported", or `None`
    /// when the library has no imported Eagle smart folders.
    pub fn smart_folder_import_summary(&self) -> Option<String> {
        let notes = self.live_library.as_ref()?.load_smart_folder_notes();
        if notes.imported == 0 && notes.skipped.is_empty() {
            return None;
        }
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let mut text = format!(
            "Imported {} Eagle Smart Folder{}",
            notes.imported,
            plural(notes.imported)
        );
        if notes.dropped_rules > 0 {
            text.push_str(&format!(
                " · {} rule{} not translated",
                notes.dropped_rules,
                plural(notes.dropped_rules)
            ));
        }
        if !notes.skipped.is_empty() {
            text.push_str(&format!(" · {} not imported", notes.skipped.len()));
        }
        if notes.dropped_rules > 0 || !notes.skipped.is_empty() {
            text.push_str(" (details in the Smart Folders tooltips)");
        }
        Some(text)
    }

    /// Persists the current smart folder list to the library database.
    /// `false` when nothing was stored (Read-Only Mode or a failed write; a toast says why).
    pub fn save_smart_folders_to_library(&mut self) -> bool {
        if self.reject_if_read_only("save smart folders") {
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            self.remember_saved_smart_folders();
            return true;
        };
        let stored = lib.load_smart_folders();
        // A preset the UI has not changed since it last loaded or saved the list follows the
        // store: another writer (the daemon's API) may have updated or deleted it meanwhile.
        // One the UI changed keeps the UI's version.
        if let Some(stored) = &stored {
            let known = &self.smart_folders_known;
            self.smart_folders.retain_mut(|preset| {
                if known.get(&preset.id) != Some(&preset.to_json()) {
                    return true;
                }
                match stored.iter().find(|s| s.id == preset.id) {
                    Some(newer) => {
                        *preset = newer.clone();
                        true
                    }
                    None => false,
                }
            });
        }
        // Presets stored after the list was loaded (an Eagle sync or the API, not delivered to
        // the UI yet) are kept; ones the UI knew and dropped were deleted on purpose.
        for stored in stored.unwrap_or_default() {
            if !self.smart_folders_known.contains_key(&stored.id)
                && !self.smart_folders.iter().any(|p| p.id == stored.id)
            {
                self.smart_folders.push(stored);
            }
        }
        if lib.save_smart_folders(&self.smart_folders).is_err() {
            self.status_toast = Some("Could not save smart folders".to_string());
            return false;
        }
        self.remember_saved_smart_folders();
        true
    }

    /// Saves the current filter set as a new smart folder named `name`.
    /// Captures every active filter, search query, tag, color, and smart-view criterion into a
    /// `SmartFolderPreset` with the given `id` and `name`. Shared by save and update flows so
    /// neither can drop newer filter fields.
    pub fn smart_folder_preset_from_current_filter(
        &self,
        id: String,
        name: String,
    ) -> SmartFolderPreset {
        // The whole tag filter, as the filter bar reads it: included, excluded, exact and Any / All.
        let (includes, excludes, any) = self.tag_filter_parts();
        let (exact_includes, exact_excludes) = self.tag_filter_exact_sets();
        let mut tags = Vec::new();
        let mut exact_tags = Vec::new();
        for id in &includes {
            if let Some(info) = self.tag_catalog.get(id) {
                if exact_includes.contains(id) {
                    exact_tags.push(info.name.clone());
                } else {
                    tags.push(info.name.clone());
                }
            }
        }
        let mut excluded_tags = Vec::new();
        let mut exact_excluded_tags = Vec::new();
        for id in &excludes {
            if let Some(info) = self.tag_catalog.get(id) {
                if exact_excludes.contains(id) {
                    exact_excluded_tags.push(info.name.clone());
                } else {
                    excluded_tags.push(info.name.clone());
                }
            }
        }
        SmartFolderPreset {
            min_rating: self.filter.min_rating,
            unseen_only: self.filter.unseen_only,
            favourites_only: self.filter.favourite_only,
            kinds: self.filter.kinds.clone(),
            orientation: self.orientation_filter,
            color: self.active_color_filter,
            extensions: self.filter.extensions.clone(),
            tags,
            excluded_tags,
            exact_tags,
            exact_excluded_tags,
            tags_any: any,
            tag_untagged: self
                .filter
                .tags
                .iter()
                .any(|p| matches!(p, phoenix_core::TagPredicate::Untagged)),
            oklab_bins: self.filter.oklab_bins.clone(),
            search_query: self.search_query.trim().to_string(),
            untagged_only: self.untagged_only,
            unsorted_only: self.unsorted_only,
            // The scope is a preference and the image-search results are session state.
            extra: ExtraQuery {
                scope: Default::default(),
                similar: None,
                ..self.extra.clone()
            },
            ..SmartFolderPreset::new(id, name)
        }
    }

    /// `false` when nothing was saved: an empty name, Read-Only Mode, or a failed write (the
    /// new preset is taken out again and the toast reports the error, never "Saved").
    pub fn save_current_filter_as_smart_folder(&mut self, name: &str) -> bool {
        if self.reject_if_read_only("save a Smart Folder") {
            return false;
        }
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        // Never reuse an id: an Undo step can still name a deleted preset's id, and restoring it
        // must not collide with a newer preset (a count-based id would be handed out again). A
        // millisecond stamp that only moves forward within the process (two saves in the same
        // millisecond still differ).
        static LAST_STAMP: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let stamp = {
            let mut last = LAST_STAMP.lock().unwrap_or_else(|e| e.into_inner());
            *last = now.max(*last + 1);
            *last
        };
        let mut id = format!("smart-{stamp}");
        while self.smart_folders.iter().any(|p| p.id == id) {
            id.push('x');
        }
        let preset = self.smart_folder_preset_from_current_filter(id, name.to_string());
        let before = self.smart_folders.clone();
        self.smart_folders.push(preset);
        if !self.commit_smart_folders(before) {
            return false;
        }
        self.status_toast = Some(format!("Saved Smart Folder “{name}”"));
        true
    }

    /// Resolves cover thumbnails for visible child folders at maximum speed:
    /// 1. Instant synchronous validated lookup from `resolved_folder_covers` (and top-candidate
    ///    RAM hits) — zero DB, zero disk writes on the UI thread! Drops stale/backed-off covers.
    /// 2. Single-pass eager QOI tile pre-decode for the top 48 visible covers.
    /// 3. Progressive mid-batch-cancellable waves on `covers_worker` (Wave 1: 48 visible;
    ///    Wave 2+: chunks of 32 up to 2,000 subfolders), respecting `covers_pending` and
    ///    `covers_empty` so same-folder refreshes never re-query empty folders.
    pub fn refresh_visible_folder_covers(&mut self, folder_ids: &[FolderId]) {
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let locked_folders = self.locked_folder_ids_set();
        let unlocked_ids: Vec<FolderId> = folder_ids
            .iter()
            .copied()
            .filter(|fid| !locked_folders.contains(fid))
            .collect();
        let folder_ids = unlocked_ids.as_slice();
        // Step 1: instant validated in-RAM cover lookup (< 0.1 ms, zero SQLite, zero disk writes).
        let instant_hits = lib.cached_folder_covers_excluding(folder_ids, &locked_folders);
        let catalog_ready = lib.is_catalog_ready();
        for &fid in folder_ids {
            if let Some(path) = instant_hits.get(&fid) {
                self.covers_empty.remove(&fid);
                self.folder_meta.entry(fid).or_default().cover_path = Some(path.clone());
            } else if let Some(meta) = self.folder_meta.get_mut(&fid)
                && let Some(existing) = meta.cover_path.as_deref()
                && (assets::is_tile_backed_off(existing) || catalog_ready)
            {
                // Cached cover failed on disk or was invalidated by a mutation/FastCatalog check.
                meta.cover_path = None;
                self.covers_empty.remove(&fid);
            }
        }

        // Step 2: kick eager decode once for already-known covers in the top 48 visible slots
        // (pushed in reverse so card 0 sits at the top of the LIFO decode stack!).
        if let Some(waker) = self.waker.clone() {
            for fid in folder_ids.iter().take(48).rev() {
                if let Some(path) = self
                    .folder_meta
                    .get(fid)
                    .and_then(|m| m.cover_path.as_ref())
                {
                    assets::prefetch_tile_eager(path, waker.clone());
                }
            }
        }

        let missing: Vec<FolderId> = folder_ids
            .iter()
            .copied()
            .filter(|id| {
                !self.covers_pending.contains(id)
                    && !self.covers_empty.contains(id)
                    && self
                        .folder_meta
                        .get(id)
                        .and_then(|m| m.cover_path.as_ref())
                        .is_none()
            })
            .take(2_000)
            .collect();
        if missing.is_empty() {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            let covers = lib.folder_covers_batch_excluding(&missing, &locked_folders);
            for &id in &missing {
                if !covers.contains_key(&id) {
                    self.covers_empty.insert(id);
                }
            }
            self.apply_covers(covers);
            return;
        };
        let wave_gen = self.covers_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let covers_gen = Arc::clone(&self.covers_generation);
        // Any prior wave is superseded by `wave_gen`, so clear old pending markers and track this wave.
        self.covers_pending.clear();
        self.covers_pending.extend(missing.iter().copied());
        let inbox = Arc::clone(&self.aux_inbox);
        self.covers_worker.submit(move || {
            let is_cancelled = || covers_gen.load(Ordering::Acquire) != wave_gen;
            // Wave 1: first 48 visible subfolders immediately (with eager tile decode).
            // Wave 2+: responsive chunks of 32 for all remaining subfolders below the fold.
            let mut offset = 0usize;
            while offset < missing.len() {
                if is_cancelled() {
                    return;
                }
                let batch_size = if offset == 0 { 48 } else { 32 };
                let end = (offset + batch_size).min(missing.len());
                let slice = missing[offset..end].to_vec();
                let covers = lib.folder_covers_batch_cancellable_excluding(
                    &slice,
                    &locked_folders,
                    &is_cancelled,
                );
                if is_cancelled() {
                    return;
                }
                if offset == 0 {
                    // Push top visible covers in reverse so card 0 decodes first in LIFO queue.
                    for fid in slice.iter().rev() {
                        if let Some(path) = covers.get(fid) {
                            assets::prefetch_tile_eager(path, waker.clone());
                        }
                    }
                }
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::Covers {
                        generation: wave_gen,
                        requested: slice,
                        covers,
                    });
                waker();
                offset = end;
            }
        });
    }

    fn apply_covers(&mut self, covers: HashMap<FolderId, PathBuf>) {
        for (fid, path) in covers {
            self.folder_meta.entry(fid).or_default().cover_path = Some(path);
        }
    }

    /// Resolves the best disk path for full-resolution viewing / Reveal in Explorer / Histogram.
    pub fn item_original_path(&self, id: ItemId) -> Option<PathBuf> {
        if let Some(lib) = &self.live_library
            && let Some(p) = lib.resolve_original_for_item(id)
        {
            return Some(p);
        }
        self.item_media_paths.get(&id).map(|(p, _)| p.clone())
    }

    /// File commands always target an original, even if a missing item still has a preview.
    pub(crate) fn file_action_path(&self, id: ItemId) -> Option<PathBuf> {
        match &self.live_library {
            Some(lib) => lib.original_asset(id),
            None => self.item_media_paths.get(&id).map(|(p, _)| p.clone()),
        }
    }

    /// Resolve a path for an explicit file operation or a player that needs it immediately.
    pub fn viewer_original_path(&self, id: ItemId) -> Option<PathBuf> {
        self.viewer_path(id, false)
    }

    /// A cold photo lookup can involve SQLite and multiple seeks on a USB drive. Keep
    /// painting the tile (or the last known original on expiry) while the worker checks.
    pub(crate) fn viewer_photo_path(&self, id: ItemId) -> Option<PathBuf> {
        self.viewer_path(id, true)
    }

    fn viewer_path(&self, id: ItemId, background: bool) -> Option<PathBuf> {
        if self
            .selected_item_detail
            .as_ref()
            .is_some_and(|detail| detail.id == id)
            && let Some(path) = self
                .inspector_extra
                .as_ref()
                .and_then(|extra| extra.original_path.clone())
        {
            return Some(path);
        }
        let now = std::time::Instant::now();
        if let Some((at, path)) = self.viewer_paths.borrow().get(&id)
            && now.duration_since(*at) < VIEWER_PATH_TTL
        {
            return path.clone();
        }
        if background && let (Some(lib), Some(wake)) = (&self.live_library, &self.waker) {
            let pane = usize::from(self.viewer_compare_item == Some(id));
            let pending = &self.viewer_path_requests[pane];
            if pending
                .get()
                .is_none_or(|(current, at)| current != id || at.elapsed() >= VIEWER_PATH_TTL)
            {
                pending.set(Some((id, now)));
                let generation = self.viewer_path_generation.load(Ordering::Acquire);
                let lib = Arc::clone(lib);
                let wake = Arc::clone(wake);
                let inbox = Arc::clone(&self.aux_inbox);
                self.viewer_path_workers[pane].submit(move || {
                    let path = lib.resolve_original_for_item(id);
                    inbox
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(AuxDelivery::ViewerPath {
                            generation,
                            pane,
                            id,
                            path,
                        });
                    wake();
                });
            }
            return self
                .viewer_paths
                .borrow()
                .get(&id)
                .and_then(|(_, path)| path.clone());
        }
        let path = self.item_original_path(id);
        self.remember_viewer_path(id, path.clone());
        path
    }

    fn remember_viewer_path(&self, id: ItemId, path: Option<PathBuf>) {
        let mut cache = self.viewer_paths.borrow_mut();
        if cache.len() >= 256
            && !cache.contains_key(&id)
            && let Some((&oldest, _)) = cache.iter().min_by_key(|(_, (at, _))| *at)
        {
            cache.remove(&oldest);
        }
        cache.insert(id, (std::time::Instant::now(), path));
    }

    /// Runs a live-library write. Without a live library (demo/offline) it succeeds trivially.
    /// On `Err` it shows a "Could not save" toast and returns `false` so the caller leaves the
    /// UI state untouched.
    pub fn persist<T>(
        &mut self,
        write: impl FnOnce(&crate::library::LiveLibrary) -> phoenix_core::Result<T>,
    ) -> bool {
        // Read-Only Mode: every library write funnels through here (ratings, favourites, tags,
        // renames, trash, moves, undo / redo), so one guard locks them all.
        if self.reject_if_item_edit_blocked("edit the library") {
            return false;
        }
        let Some(lib) = self.live_library.clone() else {
            return true;
        };
        match write(&lib) {
            Ok(_) => true,
            Err(e) => {
                self.status_toast = Some(format!("Could not save: {e}"));
                false
            }
        }
    }

    /// Persists an item rating to both in-memory UI state and the live SQLite DB
    /// (non-destructive) and records an Undo step.
    pub fn apply_item_rating(&mut self, id: ItemId, rating: u8) {
        self.apply_items_rating(&[id], rating);
    }

    /// Persists favourite toggle to in-memory state and live SQLite DB (recorded for Undo).
    pub fn apply_item_favourite(&mut self, id: ItemId, fav: bool) {
        self.apply_items_favourite(&[id], fav);
    }

    /// Persists seen state to in-memory state and live SQLite DB (recorded for Undo).
    pub fn apply_item_seen(&mut self, id: ItemId, seen: bool) {
        self.apply_items_seen(&[id], seen);
    }

    /// Persists item rename to in-memory state and live SQLite DB (recorded for Undo).
    pub fn apply_item_rename(&mut self, id: ItemId, new_name: String) {
        let trimmed = new_name.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if self.record_rename(id, &trimmed) {
            self.status_toast = Some(format!("Renamed to {trimmed}"));
        }
    }

    /// Persists item annotation/note to in-memory state and live SQLite DB (recorded for Undo).
    pub fn apply_item_annotation(&mut self, id: ItemId, note: String) {
        // (`exec_edit` clears the tiles' note cache once the write has landed.)
        let val = (!note.trim().is_empty()).then_some(note.trim().to_string());
        self.record_annotation(id, val);
    }

    /// Persists item source URL to in-memory state and live SQLite DB (recorded for Undo).
    pub fn apply_item_url(&mut self, id: ItemId, url: String) {
        let val = (!url.trim().is_empty()).then_some(url.trim().to_string());
        self.record_url(id, val);
    }

    /// Adds a user tag by name to `id` (both live SQLite and demo mode).
    pub fn apply_item_add_tag(&mut self, id: ItemId, raw_name: &str) {
        if self.reject_if_item_edit_blocked("add tags") {
            return;
        }
        let name = raw_name.trim();
        if name.is_empty() {
            return;
        }
        if self.apply_items_add_tag(&[id], name).is_some() {
            self.status_toast = Some(format!("Added tag “{name}”"));
        }
    }

    /// Removes `tag_id` from every item in `ids` in one Undo step (multi-selection Inspector).
    pub fn apply_items_remove_tag(&mut self, ids: &[ItemId], tag_id: TagId) -> bool {
        if ids.is_empty() {
            return false;
        }
        // Only the items that carried the tag are put back by Undo: it must not tag the rest.
        let had: Vec<ItemId> = match &self.live_library {
            Some(lib) => {
                let holders = lib.items_with_tag(ids, tag_id);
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
        let edit = crate::undo::Edit::RemoveTag {
            ids: ids.to_vec(),
            tag: tag_id,
        };
        if !self.exec_edit(&edit) {
            return false;
        }
        let name = self
            .tag_catalog
            .get(&tag_id)
            .map_or_else(|| format!("#{}", tag_id.0), |t| t.name.clone());
        self.record_undo(
            format!("Remove tag “{name}” from {} items", had.len()),
            crate::undo::Edit::AddTag {
                ids: had.clone(),
                tag: tag_id,
            },
            crate::undo::Edit::RemoveTag {
                ids: had,
                tag: tag_id,
            },
        );
        if let Some(item) = self
            .selected_item_detail
            .as_mut()
            .filter(|i| ids.contains(&i.id))
        {
            item.tags.retain(|t| t.tag_id != tag_id);
            if self.tag_popup.target.is_some() {
                self.refresh_tag_popup_cache();
            }
        }
        self.quick_toast(if ids.len() == 1 {
            format!("Removed “{name}”")
        } else {
            format!("Removed “{name}” from {} items", ids.len())
        });
        true
    }

    /// Removes a tag from `id` (recorded for Undo).
    pub fn apply_item_remove_tag(&mut self, id: ItemId, tag_id: TagId) {
        if self.record_remove_tag(id, tag_id)
            && let Some(item) = self.selected_item_detail.as_mut().filter(|i| i.id == id)
        {
            item.tags.retain(|t| t.tag_id != tag_id);
            if self.tag_popup.target.is_some() {
                self.refresh_tag_popup_cache();
            }
        }
    }

    /// Soft-deletes `id` into Phoenix's trash (never touches files on disk!).
    pub fn apply_item_trash(&mut self, id: ItemId) {
        if self.apply_items_trash(&[id]) {
            self.status_toast = Some("Moved to Suzaku Trash (source file untouched)".to_string());
        }
    }

    pub(crate) fn restore_demo_rows(&mut self, ids: &[ItemId]) {
        let mut rows: Vec<_> = ids
            .iter()
            .filter_map(|id| self.demo_trash.remove(id))
            .collect();
        if rows.is_empty() {
            return;
        }
        rows.sort_unstable_by_key(|row| row.position);
        let count = rows.len() as u32;
        let mut items: Vec<_> = self.store.resident().cloned().collect();
        for row in rows {
            if let Some(path) = row.media {
                self.item_media_paths.insert(row.item.id, path);
            }
            items.insert(row.position.min(items.len()), row.item);
        }
        self.set_window_items(items);
        self.total_items = self.total_items.saturating_add(count);
        self.trash_count = self.trash_count.saturating_sub(count);
    }

    /// The in-memory half of trashing `ids` (their database rows are already marked): removes
    /// them from the snapshot in one pass, fixes the counters and moves the selection on.
    pub fn finish_items_trashed(&mut self, ids: &HashSet<ItemId>) {
        let present = ids.iter().filter(|id| self.store.contains(**id)).count() as u32;
        if self.live_library.is_none()
            && !self.trash_view
            && ids.len() <= crate::ops::UNDO_MAX_ITEMS
        {
            for &id in ids {
                if let Some(position) = self.store.index_of(id)
                    && let Some(item) = self.store.get(position)
                {
                    self.demo_trash.insert(
                        id,
                        DemoTrashRow {
                            position,
                            item: item.clone(),
                            media: self.item_media_paths.get(&id).cloned(),
                        },
                    );
                }
            }
        }
        let update = self.store.remove_ids(ids);
        self.apply_store_update(update);
        for id in ids {
            self.item_media_paths.remove(id);
            self.multi_selection.remove(id);
        }
        if present > 0 && !self.trash_view {
            self.total_items = self.total_items.saturating_sub(present);
            self.trash_count = self.trash_count.saturating_add(present);
        }
        self.viewport.total_items = self.store.len() as u32;
        if self.selected_item.is_some_and(|sel| ids.contains(&sel)) {
            self.selected_item = self.store.first_id();
            self.sync_selected_detail();
        } else {
            self.sync_batch_edits_selection();
        }
    }

    /// Applies a Smart Folder preset to the active filter and opens the filtered grid.
    /// The item filter of `preset` with its tag names resolved against the live tag catalog
    /// (case-insensitive), and the tag names that no longer exist (a missing tag must be
    /// reported, never silently widen the folder).
    fn preset_filter(&self, preset: &SmartFolderPreset) -> (Filter, Vec<String>) {
        let mut missing: Vec<String> = Vec::new();
        let mut resolve = |names: &[String]| -> Vec<TagId> {
            let mut ids = Vec::new();
            for name in names {
                match self
                    .tag_catalog
                    .iter()
                    .find(|(_, info)| info.name.eq_ignore_ascii_case(name))
                {
                    Some((id, _)) => ids.push(*id),
                    None => missing.push(name.clone()),
                }
            }
            ids
        };
        let mut include_ids = resolve(&preset.tags);
        let exact_include_ids = resolve(&preset.exact_tags);
        let exact_include_set: HashSet<TagId> = exact_include_ids.iter().copied().collect();
        for id in exact_include_ids {
            if !include_ids.contains(&id) {
                include_ids.push(id);
            }
        }
        let mut exclude_ids = resolve(&preset.excluded_tags);
        let exact_exclude_ids = resolve(&preset.exact_excluded_tags);
        let exact_exclude_set: HashSet<TagId> = exact_exclude_ids.iter().copied().collect();
        for id in exact_exclude_ids {
            if !exclude_ids.contains(&id) {
                exclude_ids.push(id);
            }
        }
        let tag_preds = crate::filter_ui::tag_predicates_with_exact(
            include_ids,
            &exact_include_set,
            exclude_ids,
            &exact_exclude_set,
            preset.tags_any,
            preset.tag_untagged,
        );
        let filter = Filter {
            min_rating: preset.min_rating,
            unseen_only: preset.unseen_only,
            favourite_only: preset.favourites_only,
            kinds: preset.kinds.clone(),
            extensions: preset.extensions.clone(),
            tags: tag_preds,
            oklab_bins: preset.oklab_bins.clone(),
            ..Filter::default()
        };
        (filter, missing)
    }

    /// The query that lists exactly what opening `preset` shows (everything, not one folder),
    /// excluding currently locked folders.
    fn smart_folder_query(&self, preset: &SmartFolderPreset) -> LiveQuery {
        let (filter, _) = self.preset_filter(preset);
        let mut extra = preset.extra.clone();
        extra.scope = self.extra.scope;
        extra.excluded_folders = self.locked_folder_ids_set();
        LiveQuery {
            folder: None,
            search: preset.search_query.clone(),
            filter,
            include_subfolders: self.include_subfolders,
            orientation: preset.orientation,
            color: preset.color,
            untagged_only: preset.untagged_only,
            unsorted_only: preset.unsorted_only,
            trash_view: false,
            sort_key: self.sort_key,
            sort_dir: self.sort_dir,
            extra: extra.resolved(crate::filters::now_ms()),
        }
    }

    /// Keeps [`Self::smart_folder_counts`] current: when the warm catalog's stamp, the presets,
    /// the tag catalog, or the lock epoch changed since the last request (at most once a second)
    /// the counts are recomputed on a worker from the catalog alone, never from SQLite on the
    /// shared query connection. Cheap when nothing changed (one lock read), so `on_poll` calls it
    /// freely.
    ///
    /// Returns when to poll again: a change that arrives inside the one-second throttle would
    /// otherwise be seen only at the next unrelated poll (a quiet window never polls), so the
    /// caller schedules a wake for the rest of the interval.
    pub fn poll_smart_folder_counts(&mut self) -> Option<std::time::Duration> {
        let lib = self.live_library.clone()?;
        if self.smart_folders.is_empty() {
            return None;
        }
        let Some(stamp) = lib.catalog_stamp() else {
            return Some(std::time::Duration::from_secs(1));
        };
        let key = (
            stamp,
            self.smart_folders_rev,
            self.smart_folders.len(),
            self.tag_catalog.len(),
            self.lock_epoch,
        );
        if self.smart_counts_key == Some(key) {
            return None;
        }
        const THROTTLE: std::time::Duration = std::time::Duration::from_secs(1);
        if let Some(wait) = self
            .smart_counts_started
            .map(|t| THROTTLE.saturating_sub(t.elapsed()))
            .filter(|wait| !wait.is_zero())
        {
            return Some(wait);
        }
        self.smart_counts_started = Some(std::time::Instant::now());
        self.smart_counts_key = Some(key);
        let queries: Vec<(String, LiveQuery)> = self
            .smart_folders
            .iter()
            .map(|p| (p.id.clone(), self.smart_folder_query(p)))
            .collect();
        // `None` while the catalog is stale: a count read from nothing is not zero.
        let compute = move || -> Option<HashMap<String, u32>> {
            if !lib.catalog_is_fresh() {
                // Counts as a query on the stale catalog: holds it and arms the one-shot
                // re-check, so a stale rebuild that landed during a burst settles without a
                // click. (A foreign commit on a fresh catalog does not change the poll key, so
                // it is noticed by the next query instead.)
                let _ = lib.with_fresh_catalog(|_| ());
                return None;
            }
            let counts: HashMap<String, u32> = queries
                .iter()
                .filter_map(|(id, q)| lib.catalog_match_count(q).map(|n| (id.clone(), n)))
                .collect();
            // It may have gone stale while the counts were being read.
            lib.catalog_is_fresh().then_some(counts)
        };
        match self.waker.clone() {
            None => match compute() {
                Some(counts) => self.smart_folder_counts = counts,
                None => self.smart_counts_key = None,
            },
            Some(waker) => {
                let inbox = Arc::clone(&self.aux_inbox);
                self.smart_counts_worker.submit(move || {
                    let counts = compute();
                    inbox
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(AuxDelivery::SmartFolderCounts { key, counts });
                    waker();
                });
            }
        }
        None
    }

    /// Keeps the first click on a sidebar view and on `Random Folder` instant: once the catalog
    /// is fresh, a worker resolves the thumbnails of each view's first page and queues their
    /// tiles, and the same for a small pool of random folders picked ahead of time (a click on
    /// `Random Folder` opens the next one from the pool, see [`Self::take_random_pick`]), and
    /// the All Tags data is loaded. The UI thread only decides *whether* to start (a `try_read`
    /// of the catalog stamp and a `try_lock` of the shared progress, both non-blocking); the
    /// freshness check, the sampling and the warming run on the worker, which never reads a
    /// stale catalog and records nothing as warm unless it ran against a fresh one. Cheap when
    /// nothing changed, so `on_poll` calls it freely; returns when to poll again.
    pub fn poll_prewarm(&mut self) -> Option<std::time::Duration> {
        let lib = self.live_library.clone()?;
        let waker = self.waker.clone()?;
        let Some(stamp) = lib.catalog_stamp() else {
            return Some(PrewarmShared::RETRY);
        };
        let now = std::time::Instant::now();
        let Ok(mut shared) = self.prewarm.try_lock() else {
            return Some(std::time::Duration::from_millis(100));
        };
        let (views, want) = match shared.plan(stamp, now) {
            PrewarmPlan::Idle => return None,
            PrewarmPlan::Wait(wait) => return Some(wait),
            PrewarmPlan::Run { views, want } => (views, want),
        };
        shared.running = true;
        shared.last_submit = Some(now);
        drop(shared);
        if views {
            self.ensure_tags_browser_loaded();
        }
        let base = self
            .base_sort
            .map_or((self.sort_key, self.sort_dir), |o| (o.key, o.dir));
        let job = PrewarmJob {
            views,
            want,
            stamp,
            exclude: self.active_folder,
            base_sort: base,
            overrides: self.prefs.folder_sort_overrides.clone(),
            include_subfolders: self.include_subfolders,
        };
        let shared = Arc::clone(&self.prewarm);
        let cancelled = library_cancel(current_library_generation());
        self.prewarm_worker.submit(move || {
            let _running = PrewarmRunning(Arc::clone(&shared));
            run_prewarm(&lib, &shared, &job, &cancelled);
            waker();
        });
        None
    }

    /// The next `Random Folder` target from the prewarmed pool (never `exclude`, the open
    /// folder; a folder that has since lost its items is skipped). `None` when the pool is
    /// empty or busy (the worker is adding to it), the caller then picks straight from the
    /// folder list.
    pub(crate) fn take_random_pick(&mut self, exclude: Option<FolderId>) -> Option<FolderId> {
        let mut shared = self.prewarm.try_lock().ok()?;
        while let Some(pos) = shared.pool.iter().position(|&id| Some(id) != exclude) {
            let id = shared.pool.remove(pos);
            if self.folder(id).is_some_and(|f| f.item_count > 0) {
                // A library with fewer eligible folders than the pool size can use it again.
                shared.exhausted = None;
                return Some(id);
            }
        }
        None
    }

    /// Replaces the Random Folder pool (tests).
    #[cfg(test)]
    pub(crate) fn set_random_pool(&mut self, pool: Vec<FolderId>) {
        self.prewarm.lock().unwrap().pool = pool;
    }

    #[cfg(test)]
    pub(crate) fn random_pool(&self) -> Vec<FolderId> {
        self.prewarm.lock().unwrap().pool.clone()
    }

    pub fn apply_smart_folder(&mut self, preset_id: &str) {
        let Some(preset) = self
            .smart_folders
            .iter()
            .find(|p| p.id == preset_id)
            .cloned()
        else {
            return;
        };
        let (filter, missing) = self.preset_filter(&preset);
        self.filter_ui.tag_any = preset.tags_any && preset.exact_tags.is_empty();
        let scope = self.extra.scope;
        self.extra = preset.extra.clone();
        self.extra.scope = scope;
        self.active_smart_folder = Some(preset.id);
        self.active_tag_group = None;
        self.cancel_board_crop();
        self.active_view = ActiveView::AllItems;
        self.active_folder = None;
        self.trash_view = false;
        self.untagged_only = preset.untagged_only;
        self.unsorted_only = preset.unsorted_only;
        self.tags_browser_open = false;
        self.filter = filter;
        self.search_query.clone_from(&preset.search_query);
        self.search_edit = TextEdit::new(&preset.search_query);
        self.orientation_filter = preset.orientation;
        self.active_color_filter = preset.color;
        self.cancel_semantic_search();
        self.trigger_semantic_search();
        self.refresh_live_query();
        self.status_toast = Some(if missing.is_empty() {
            format!("Smart Folder: {}", preset.name)
        } else {
            // A missing tag would otherwise silently widen the folder: say so.
            format!(
                "Smart Folder: {} · tag(s) not found: {}",
                preset.name,
                missing.join(", ")
            )
        });
    }

    /// Clears every filter criterion (tags, extensions, colors/oklab_bins, kinds, rating,
    /// orientation, unseen/favorites, search text) without altering the open folder or view mode.
    pub fn clear_filter_criteria(&mut self) {
        self.filter = Filter::default();
        self.orientation_filter = None;
        self.active_color_filter = None;
        // Reset All also stops a search still ranking in the background.
        self.cancel_image_search();
        self.filter_ui.image_prev_view = None;
        self.extra.clear_predicates();
        self.cancel_semantic_search();
        self.untagged_only = false;
        self.unsorted_only = false;
        self.active_tag_group = None;
        self.search_query.clear();
        self.search_edit = TextEdit::default();
        if self.status_toast_filter.is_some() {
            self.status_toast = None;
            self.status_toast_filter = None;
        }
    }

    /// Resets every active filter and smart-view flag, closing popovers and forcing an immediate
    /// uncached re-query so stale filters can never linger anywhere in the UI.
    pub fn clear_all_filters(&mut self) {
        self.clear_filter_criteria();
        self.filter_popover_open = false;
        self.trash_view = false;
        self.tags_browser_open = false;
        self.active_smart_folder = None;
        self.active_tag_group = None;
        if matches!(self.active_view, ActiveView::Duplicates | ActiveView::Board) {
            self.cancel_board_crop();
            self.active_view = ActiveView::AllItems;
        }
        self.last_query = None;
        self.refresh_live_query();
    }

    /// Invalidates cached and in-flight batch-inspector metadata for this `DesktopState`.
    pub(crate) fn invalidate_multi_meta(&self) {
        self.multi_meta_generation.fetch_add(1, Ordering::SeqCst);
        *self.multi_meta_cache.borrow_mut() = None;
        self.multi_meta_pending.set(None);
    }

    /// Order-independent fingerprint of `multi_selection` without allocating or sorting.
    pub(crate) fn multi_selection_fingerprint(&self) -> Option<u64> {
        let len = self.multi_selection.len();
        if len == 0 {
            return None;
        }
        let mut sum = 0u64;
        let mut xor = 0u64;
        for id in &self.multi_selection {
            let mut x = u64::from(id.0).wrapping_add(0x9e37_79b9_7f4a_7c15);
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^= x >> 31;
            sum = sum.wrapping_add(x);
            xor ^= x.rotate_left(17);
        }
        Some(sum ^ xor ^ (len as u64).rotate_left(41))
    }

    pub(crate) fn has_batch_edit_drafts(&self) -> bool {
        !self.batch_note_input.is_empty()
            || !self.batch_note_edit.text.is_empty()
            || !self.batch_url_input.is_empty()
            || !self.batch_url_edit.text.is_empty()
            || !self.batch_folder_input.is_empty()
            || !self.batch_folder_edit.text.is_empty()
    }

    pub(crate) fn clear_batch_edits(&mut self) {
        self.batch_note_input.clear();
        self.batch_note_edit = TextEdit::default();
        self.batch_url_input.clear();
        self.batch_url_edit = TextEdit::default();
        self.batch_folder_input.clear();
        self.batch_folder_edit = TextEdit::default();
        self.batch_edits_selection = None;
    }

    /// Clears transient batch inspector drafts whenever `multi_selection` changes so text typed
    /// for one selection never leaks onto another.
    pub fn sync_batch_edits_selection(&mut self) {
        let current = self.multi_selection_fingerprint();
        if self.batch_edits_selection == current {
            return;
        }
        if self.has_batch_edit_drafts() {
            self.clear_batch_edits();
        }
        self.batch_edits_selection = current;
    }

    /// Clears the selection and the loaded detail (Esc).
    pub fn clear_selection(&mut self) {
        self.sticky_multiselect_armed = false;
        self.multi_selection.clear();
        self.selected_item = None;
        self.selected_item_detail = None;
        self.sync_tag_popup_after_detail_clear();
        self.sync_batch_edits_selection();
    }

    /// Moves the cursor to the item after the current primary selection
    /// (J / down-arrow). With no selection, selects the first item; clamped at the end of the
    /// list. The grid scrolls just enough to keep the item in view.
    pub fn select_next_item(&mut self) {
        let Some(idx) = self.selected_item_index() else {
            if let Some(first) = self.store.first_id() {
                self.select_single(first);
                self.scroll_to_index(0);
            }
            return;
        };
        if let Some(next) = self.store.id_at(idx + 1) {
            self.select_single(next);
            self.scroll_to_index(idx + 1);
        }
    }

    /// Moves the cursor to the item before the current primary selection
    /// (K / up-arrow). With no selection, selects the last item; clamped at the start of the
    /// list.
    pub fn select_prev_item(&mut self) {
        let Some(idx) = self.selected_item_index() else {
            if let Some(last) = self.store.last_id() {
                self.select_single(last);
                self.scroll_to_index(self.store.len() - 1);
            }
            return;
        };
        if idx > 0
            && let Some(prev) = self.store.id_at(idx - 1)
        {
            self.select_single(prev);
            self.scroll_to_index(idx - 1);
        }
    }

    // ── Scrolling ───────────────────────────────────────────────────────────────────────

    /// Current scroll offset in pixels (`f64`: 200 k+ rows must not lose precision).
    pub fn scroll_px(&self) -> f64 {
        if let Some(px) = self.pending_scroll.get() {
            return px;
        }
        // The unit of `first_row` is whatever the canvas was last drawn with (one pixel for the
        // justified layout, the row pitch otherwise), which can be newer than `viewport`.
        let unit = self
            .scroll_geom
            .borrow()
            .as_ref()
            .map_or(self.viewport.row_height, ScrollGeom::unit_height);
        GridViewport {
            row_height: unit.max(1.0),
            ..self.viewport
        }
        .scroll_px()
    }

    /// Scrolls the item canvas to the pixel offset `px` (clamped to the content). A no-op until
    /// the canvas has been drawn once, because its geometry is only known then.
    pub fn set_scroll_px(&mut self, px: f64) {
        let Some(geom) = self.scroll_geom.borrow().clone() else {
            return;
        };
        let (units, columns) = geom.viewport_units();
        self.pending_scroll.set(None);
        let px = if px.is_finite() { px } else { 0.0 };
        let (first_row, sub) = split_scroll(px.clamp(0.0, geom.max_scroll()), geom.unit_height());
        self.viewport.total_items = units;
        self.viewport.columns = columns;
        self.viewport.row_height = geom.unit_height();
        self.viewport.first_row = first_row;
        self.viewport.sub_row_offset = sub;
    }

    /// Scrolls the item canvas by `delta` pixels in the geometry it was last drawn with.
    /// `false` (nothing moved) until the canvas has been drawn once.
    pub fn scroll_by_px(&mut self, delta: f64) -> bool {
        if self.scroll_geom.borrow().is_none() || !delta.is_finite() {
            return false;
        }
        self.set_scroll_px(self.scroll_px() + delta);
        true
    }

    /// Scrolls so list position `index` is visible, moving as little as possible.
    pub fn scroll_to_index(&mut self, index: usize) {
        let target = {
            let guard = self.scroll_geom.borrow();
            guard
                .as_ref()
                .and_then(|geom| geom.scroll_to_reveal(index, self.scroll_px(), 8.0))
        };
        if let Some(px) = target {
            self.set_scroll_px(px);
        }
    }

    /// The scrollbar thumb for the canvas as last drawn, for a track `track_h` tall.
    pub fn scrollbar_geometry(
        &self,
        track_h: f32,
    ) -> Option<crate::grid_layout::ScrollbarGeometry> {
        let guard = self.scroll_geom.borrow();
        let geom = guard.as_ref()?;
        crate::grid_layout::ScrollbarGeometry::new(
            geom.content_h(),
            geom.viewport_h(),
            self.scroll_px(),
            track_h,
        )
    }

    /// Home: scrolls to the top of the list.
    pub fn scroll_to_start(&mut self) {
        self.set_scroll_px(0.0);
    }

    /// End: scrolls to the bottom of the list.
    pub fn scroll_to_end(&mut self) {
        let max = self
            .scroll_geom
            .borrow()
            .as_ref()
            .map_or(0.0, ScrollGeom::max_scroll);
        self.set_scroll_px(max);
    }

    /// PageUp / PageDown: scrolls by `direction` (`-1` / `+1`) pages, a page being the viewport
    /// height minus a little overlap.
    pub fn scroll_by_pages(&mut self, direction: i32) {
        let page = {
            let guard = self.scroll_geom.borrow();
            let Some(geom) = guard.as_ref() else {
                return;
            };
            (f64::from(geom.viewport_h()) * 0.9).max(1.0)
        };
        self.set_scroll_px(self.scroll_px() + page * f64::from(direction.signum()));
    }

    /// Steps to the next sibling folder of the active folder (`]`), wrapping to the first
    /// sibling. At the library root it opens the first top-level folder. Always goes through
    /// [`Self::open_folder_generic`], so the view, history, sidebar, folder bar and query all
    /// follow and the full library is never queried by accident.
    pub fn next_set(&mut self) {
        self.step_set(true);
    }

    /// Steps to the previous sibling folder (`[`), wrapping to the last sibling. At the library
    /// root it opens the last top-level folder.
    pub fn prev_set(&mut self) {
        self.step_set(false);
    }

    /// Steps to the next creator (Shift+`]`): jumps to the sibling ring of the folder that owns
    /// the active folder in the category → creator → set hierarchy (D34).
    pub fn next_creator(&mut self) {
        self.step_creator(true);
    }

    /// Steps to the previous creator (Shift+`[`), mirroring `next_creator`.
    pub fn prev_creator(&mut self) {
        self.step_creator(false);
    }

    fn step_set(&mut self, forward: bool) {
        let target = match self.active_folder {
            Some(id) => self.step_target(id, forward),
            None => self.top_level_end(forward),
        };
        if let Some(target) = target {
            self.open_folder_generic(target);
        }
    }

    fn step_creator(&mut self, forward: bool) {
        let target = match self.active_folder {
            Some(id) => self
                .creator_frame(id)
                .and_then(|frame| self.step_target(frame, forward)),
            None => self.top_level_end(forward),
        };
        if let Some(target) = target {
            self.open_folder_generic(target);
        }
    }

    /// First (`forward`) or last top-level folder, from the cached ring (no scan).
    fn top_level_end(&self, forward: bool) -> Option<FolderId> {
        self.with_folder_index(|index| {
            let ring = index.rings.get(&None)?;
            if forward { ring.first() } else { ring.last() }.copied()
        })
    }

    /// The neighbour of `from` in its sibling ring (wrapping); `None` without siblings.
    fn step_target(&self, from: FolderId, forward: bool) -> Option<FolderId> {
        let ring = self.sibling_ring(from);
        if ring.len() <= 1 {
            return None;
        }
        let pos = ring.iter().position(|&s| s == from)?;
        let next = if forward {
            (pos + 1) % ring.len()
        } else {
            (pos + ring.len() - 1) % ring.len()
        };
        Some(ring[next])
    }

    /// Sets the grid column count, clamped to the supported `2..=10` range
    /// (D34 zoom slider), keeping `viewport.columns` in sync. The scroll
    /// position is rebased so the item under the viewport's top edge stays
    /// put, then clamped so the viewport never lands past the last row. In the Justified
    /// layout the scroll offset is pixel based and is left alone.
    pub fn set_grid_columns(&mut self, cols: u32) {
        let cols = cols.clamp(2, 10);
        self.grid_columns_manual = true;
        if cols == self.viewport.columns {
            self.grid_columns = cols;
            return;
        }
        if self.scroll_geom.borrow().is_some() {
            // A drawn canvas rebases its own scroll onto the item at the top when the zoom
            // changes its geometry (see `grid::frame_scroll`).
            self.grid_columns = cols;
            self.viewport.columns = cols;
            return;
        }
        let row_h = self.viewport.row_height.max(1.0) as f64;
        let progress = self.viewport.first_row as f64 + self.viewport.sub_row_offset as f64 / row_h;
        let item_progress = progress * self.viewport.columns as f64;

        self.grid_columns = cols;
        self.viewport.columns = cols;

        // Justified rows scroll as one virtual column of pixel-scrolled rows (`grid.rs`), so
        // the offset is not an item count divided by the zoom: rescaling it by `old / new`
        // columns would fling the view. Keep it as is; the grid clamps it against the real
        // packed row count on the next frame.
        if self.layout_mode == LayoutMode::Justified {
            return;
        }

        self.viewport.first_row = (item_progress / cols as f64).floor() as u32;
        self.viewport.sub_row_offset = ((item_progress % cols as f64) / cols as f64 * row_h) as f32;

        // Clamp against the item count, falling back to the library's top-level
        // total when the viewport count is not wired up yet (W3-06).
        let mut bound = self.viewport;
        if bound.total_items == 0 {
            bound.total_items = self.total_items;
        }
        let (max_row, max_sub) = bound.max_scroll_position();
        if self.viewport.first_row > max_row
            || (self.viewport.first_row == max_row && self.viewport.sub_row_offset > max_sub)
        {
            self.viewport.first_row = max_row;
            self.viewport.sub_row_offset = max_sub;
        }
    }

    /// Flips between dark and light theme.
    pub fn toggle_theme(&mut self) {
        self.dark = !self.dark;
    }

    /// Opens or closes the Info (inspector) panel independently of the AI assistant.
    pub fn toggle_inspector(&mut self) {
        self.inspector_open = !self.inspector_open;
        if !self.inspector_open {
            self.hovered_rating_star = None;
        }
    }

    /// Opens or closes the AI assistant panel independently so Info, AI and Viewer can all
    /// stay docked side-by-side at once.
    pub fn toggle_assistant(&mut self) {
        self.assistant_open = !self.assistant_open;
    }

    /// Whether the Inspector dock renders.
    pub fn inspector_docked(&self) -> bool {
        self.inspector_open
    }

    /// Whether the Assistant dock renders.
    pub fn assistant_docked(&self) -> bool {
        self.assistant_open
    }

    /// Retained for preferences/API compatibility; Info and Assistant now always dock
    /// independently and can be moved or stacked via their dock buttons.
    pub fn set_right_studio_split(&mut self, split: bool) {
        self.right_studio_split = split;
        self.sync_ui_prefs();
    }

    /// Sets "include subfolders" for folder views, persists it and re-queries.
    pub fn set_include_subfolders(&mut self, include: bool) {
        self.include_subfolders = include;
        self.sync_ui_prefs();
        self.refresh_live_query();
    }

    /// Shows or hides grid captions and persists the choice.
    pub fn set_show_captions(&mut self, show: bool) {
        self.show_captions = show;
        self.sync_ui_prefs();
    }

    /// Copies the persisted UI flags (`include_subfolders`, `show_captions`,
    /// `right_studio_split`) into `prefs` and saves when any changed. Cheap enough to run on
    /// every poll, so writes from MCP, the palette or keyboard shortcuts persist too.
    pub fn sync_ui_prefs(&mut self) -> bool {
        let changed = self.prefs.include_subfolders != self.include_subfolders
            || self.prefs.show_captions != self.show_captions
            || self.prefs.right_studio_split != self.right_studio_split;
        if changed {
            self.prefs.include_subfolders = self.include_subfolders;
            self.prefs.show_captions = self.show_captions;
            self.prefs.right_studio_split = self.right_studio_split;
            self.prefs.save();
        }
        changed
    }

    /// The folder whose sort can be remembered: the open folder in a folder view.
    fn sort_scope_folder(&self) -> Option<FolderId> {
        matches!(
            self.active_view,
            ActiveView::SetDetail | ActiveView::SetsGrid
        )
        .then_some(self.active_folder)
        .flatten()
        .filter(|_| !self.trash_view && self.active_smart_folder.is_none())
    }

    fn current_sort(&self) -> SortOrder {
        SortOrder {
            key: self.sort_key,
            dir: self.sort_dir,
        }
    }

    /// Picks a library sort the way the sort popover and the List View headers do: choosing
    /// the active key again flips its direction, a new key starts at `default_dir`, and
    /// `Random` reseeds. The choice is remembered for the open folder and re-queries the grid.
    pub fn choose_sort(&mut self, key: SortKey, default_dir: SortDir) {
        let same = std::mem::discriminant(&self.sort_key) == std::mem::discriminant(&key);
        if matches!(key, SortKey::Random(_)) {
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(42, |d| u64::from(d.subsec_nanos()) ^ d.as_secs());
            self.sort_key = SortKey::Random(seed.max(1));
            self.sort_dir = SortDir::Desc;
        } else if same {
            self.sort_dir = if self.sort_dir == SortDir::Asc {
                SortDir::Desc
            } else {
                SortDir::Asc
            };
        } else {
            self.sort_key = key;
            self.sort_dir = default_dir;
        }
        self.remember_folder_sort();
        self.refresh_live_query();
    }

    /// Visible List View columns, normalized: `Name` first, each column once.
    pub fn list_columns(&self) -> Vec<ListColumn> {
        let mut out = vec![ListColumn::Name];
        for &column in &self.prefs.list_columns {
            if !out.contains(&column) {
                out.push(column);
            }
        }
        out
    }

    /// A List View column's width: the user's dragged width (clamped) or its default.
    pub fn list_column_width(&self, column: ListColumn) -> f32 {
        self.prefs
            .list_column_widths
            .get(&column)
            .copied()
            .filter(|w| w.is_finite())
            .map_or(column.default_width(), |w| {
                w.clamp(LIST_COLUMN_MIN_W, LIST_COLUMN_MAX_W)
            })
    }

    /// Sets a column's width live during a resize drag (clamped); the drag saves on release.
    pub fn set_list_column_width(&mut self, column: ListColumn, width: f32) -> f32 {
        let width = if width.is_finite() {
            width.clamp(LIST_COLUMN_MIN_W, LIST_COLUMN_MAX_W).round()
        } else {
            column.default_width()
        };
        self.prefs.list_column_widths.insert(column, width);
        width
    }

    /// Shows or hides a List View column (`Name` is locked on) and saves the choice.
    pub fn toggle_list_column(&mut self, column: ListColumn) {
        if column == ListColumn::Name {
            return;
        }
        let mut columns = self.list_columns();
        if let Some(pos) = columns.iter().position(|c| *c == column) {
            columns.remove(pos);
        } else {
            columns.push(column);
        }
        self.prefs.list_columns = columns;
        self.save_prefs();
    }

    /// Restores the default List View columns and every column's default width.
    pub fn reset_list_columns(&mut self) {
        self.prefs.list_columns = ListColumn::DEFAULT.to_vec();
        self.prefs.list_column_widths.clear();
        self.save_prefs();
    }

    /// The active folder row's marquee travel in points (`0.0` when its name fits, nothing is
    /// selected, or the sidebar is collapsed). A host can poll this to keep frames coming
    /// while a selected long folder name scrolls; the sidebar's keyframes run on the render
    /// clock on their own.
    #[cfg(test)]
    pub fn active_folder_marquee_travel(&self) -> f32 {
        crate::sidebar::active_folder_marquee_travel(self)
    }

    /// Whether the selected folder's name is long enough to scroll in the sidebar.
    #[cfg(test)]
    pub fn has_active_folder_marquee(&self) -> bool {
        self.active_folder_marquee_travel() > 0.0
    }

    /// The active folder name's marquee offset at the poll clock (`viewer_clock_s`).
    #[cfg(test)]
    pub fn active_folder_marquee_offset(&self) -> f32 {
        folder_marquee_offset(self.active_folder_marquee_travel(), self.viewer_clock_s)
    }

    /// Remembers the current sort for the open folder (call after the user picks a sort).
    /// Outside a folder the choice becomes the library-wide sort.
    pub fn remember_folder_sort(&mut self) {
        let current = self.current_sort();
        if let Some(folder) = self.sort_scope_folder() {
            if self.prefs.folder_sort_overrides.get(&folder) != Some(&current) {
                self.prefs.folder_sort_overrides.insert(folder, current);
                self.prefs.save();
            }
            self.sort_owner_folder = Some(folder);
        } else {
            self.base_sort = Some(current);
            self.sort_owner_folder = None;
        }
    }

    /// Applies the remembered sort of the location being shown: the open folder's override,
    /// or the library-wide sort when leaving a folder that had one. Runs before every query,
    /// so it is idempotent while the location stays the same.
    pub fn sync_folder_sort(&mut self) {
        let current = self.current_sort();
        let scope = self.sort_scope_folder();
        match self.sort_owner_folder {
            // A sort change made while an overridden folder is open updates its memory. A view
            // switch that also sets a sort (Recent) has left the folder: its memory stays.
            Some(owner) if scope == Some(owner) => {
                if self.prefs.folder_sort_overrides.get(&owner) != Some(&current) {
                    self.prefs.folder_sort_overrides.insert(owner, current);
                    self.prefs.save();
                }
            }
            Some(_) => {}
            None => self.base_sort = Some(current),
        }
        let target = match scope.and_then(|f| self.prefs.folder_sort_overrides.get(&f)) {
            Some(order) => {
                self.sort_owner_folder = scope;
                *order
            }
            None => {
                self.sort_owner_folder = None;
                self.base_sort.unwrap_or(current)
            }
        };
        self.sort_key = target.key;
        self.sort_dir = target.dir;
    }

    /// Toggles a `Has(tag)` / `HasExact(tag)` filter without touching other tag predicates, the
    /// open folder or the navigation history (Inspector tag pills).
    pub fn toggle_tag_filter(&mut self, tag_id: TagId) -> bool {
        let pos = self.filter.tags.iter().position(|p| {
            matches!(
                p,
                phoenix_core::TagPredicate::Has(id) | phoenix_core::TagPredicate::HasExact(id)
                    if *id == tag_id
            )
        });
        let added = match pos {
            Some(pos) => {
                self.filter.tags.remove(pos);
                false
            }
            None => {
                self.filter
                    .tags
                    .push(phoenix_core::TagPredicate::Has(tag_id));
                true
            }
        };
        self.refresh_live_query();
        added
    }

    /// Loads the Inspector folder notes editor for `folder` (no-op when already loaded).
    pub fn load_folder_description_edit(&mut self, folder: FolderId) {
        if self.folder_description_target == Some(folder) {
            return;
        }
        let text = self
            .folder(folder)
            .and_then(|f| f.description.clone())
            .unwrap_or_default();
        self.folder_description_edit = TextEdit::new(&text);
        self.folder_description_target = Some(folder);
    }

    /// Saves folder notes typed in the Inspector to memory and the live library.
    pub fn apply_folder_description(&mut self, folder: FolderId, text: &str) {
        if self.reject_if_read_only("edit folder notes") {
            return;
        }
        let trimmed = text.trim();
        let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
        if self.folder(folder).is_some_and(|f| f.description == value) {
            return;
        }
        if let Some(lib) = self.live_library.clone()
            && let Err(e) = lib.update_folder_description(folder, trimmed.to_string())
        {
            self.status_toast = Some(format!("Could not save folder notes: {e}"));
            return;
        }
        if let Some(f) = self.folders.iter_mut().find(|f| f.id == folder) {
            f.description = value;
        }
        self.touch_folder_rows();
    }

    /// Ctrl/Cmd+V and File > Import from Clipboard: local file paths are imported into the
    /// open folder at once; `http(s)://` URLs are downloaded off-thread, then imported. With
    /// neither, raw image data (a screenshot, a browser's "Copy image") is imported as a PNG
    /// through the same path (see [`Self::import_clipboard_image`]). Files and URLs win over the
    /// image: file managers put an icon or preview bitmap next to the files they copy.
    /// Returns `false` (with a toast) when the clipboard holds nothing importable.
    pub fn paste_import(&mut self, content: &rune::ClipboardContent) -> bool {
        if self.reject_if_read_only("import pasted files") {
            return true;
        }
        let (mut paths, urls) = parse_paste_targets(content.text());
        for f in content.files() {
            if !paths.contains(f) {
                paths.push(f.clone());
            }
        }
        if paths.is_empty() && urls.is_empty() {
            let Some(image) = content.image() else {
                self.status_toast =
                    Some("The clipboard has no files, image or http(s) URLs to import".to_string());
                return false;
            };
            if self.live_library.is_none() {
                self.status_toast = Some("Open a Suzaku library to import files".to_string());
                return false;
            }
            self.import_clipboard_image(image.clone());
            return true;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to import files".to_string());
            return false;
        }
        if !paths.is_empty() {
            self.import_paths(paths);
        }
        if !urls.is_empty() {
            self.status_toast = Some(format!("Downloading {} pasted URL(s)…", urls.len()));
            let inbox = Arc::clone(&self.aux_inbox);
            let waker = self.waker.clone();
            std::thread::spawn(move || {
                let (downloads, failed) = download_urls_to_temp(&urls);
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::PastedDownloads { downloads, failed });
                if let Some(w) = waker {
                    w();
                }
            });
        }
        true
    }

    /// Opens or closes the command palette (Ctrl+K / Esc).
    pub fn toggle_command_palette(&mut self) {
        self.command_palette_open = !self.command_palette_open;
    }

    /// Replaces the command-palette query from app code, keeping the field's bound
    /// [`TextEdit`] in sync so the caret sits at the end of the new text.
    pub fn set_command_palette_query(&mut self, query: impl Into<String>) {
        let query = query.into();
        self.command_palette_query.clone_from(&query);
        self.command_palette_edit.replace_text(query);
    }

    /// Refreshes the cached search autocomplete suggestions only when `(query, tag_count, folder_count)`
    /// changed so `search_autocomplete_popover` never scans 54k folders per frame.
    pub fn refresh_search_ac_cache(&mut self) {
        let key = (
            self.search_query.clone(),
            self.tag_catalog.len(),
            self.folders.len(),
        );
        if self.search_ac_cache_key == key && !self.search_ac_cache.is_empty() {
            return;
        }
        self.search_ac_cache = self.search_autocomplete_suggestions(&self.search_query);
        self.search_ac_cache_key = key;
        if self.search_ac_index >= self.search_ac_cache.len() {
            self.search_ac_index = 0;
        }
    }

    /// Opens the full-bleed viewer for `id` (keyboard / instant path — 0 ms animation).
    pub fn open_viewer(&mut self, id: ItemId) {
        self.viewer_tap = crate::tap_debounce::TapDebounce::default();
        self.viewer_opened_by_pointer = false;
        self.viewer_open = true;
        self.viewer_loupe_active = false;
        self.select_single(id);
    }

    /// Opens the full-bleed viewer from a pointer gesture (double-click / expand button) so
    /// Rune's shared-element `matched` flight carries the thumbnail smoothly into the darkroom.
    pub fn open_viewer_pointer(&mut self, id: ItemId) {
        self.viewer_tap = crate::tap_debounce::TapDebounce::default();
        self.viewer_opened_by_pointer = true;
        self.viewer_open = true;
        self.viewer_loupe_active = false;
        self.select_single(id);
    }

    /// Opens the viewer on the photo "Random Image" picked once the snapshot holding it has
    /// landed (its id lookup is built off the UI thread). Returns `true` while still waiting.
    pub fn finish_random_image(&mut self) -> bool {
        let Some((id, since)) = self.pending_random_image else {
            return false;
        };
        let locked_folders = self.locked_folder_ids_set();
        if !locked_folders.is_empty() {
            let is_locked = self
                .store
                .get_by_id(id)
                .is_some_and(|it| it.folders.iter().any(|f| locked_folders.contains(f)))
                || self.live_library.as_ref().is_some_and(|lib| {
                    lib.with_fresh_catalog_nonblocking(|cat| {
                        cat.is_item_in_folders(id, &locked_folders)
                    })
                    .unwrap_or_else(|| {
                        let set: HashSet<FolderId> = locked_folders.iter().copied().collect();
                        lib.locked_item_ids_among(&[id], &set)
                            .map_or(true, |locked| locked.contains(&id))
                    })
                });
            if is_locked {
                self.pending_random_image = None;
                return false;
            }
        }
        let snapshot = Arc::clone(self.store.snapshot());
        if !snapshot.has_lookup() {
            crate::item_store::prewarm_lookup_bg(&snapshot);
        } else if let Some(index) = snapshot.index_of(id) {
            self.pending_random_image = None;
            self.store.request_around(index, 24);
            self.open_viewer(id);
            return false;
        }
        if since.elapsed() > std::time::Duration::from_secs(8) {
            self.pending_random_image = None;
            self.status_toast = Some("Could not open a random image".to_string());
            return false;
        }
        true
    }

    /// The poll step of [`Self::finish_random_image`]: `true` when the viewer opened.
    pub fn finish_random_image_poll(&mut self) -> bool {
        let waiting = self.pending_random_image.is_some();
        waiting && !self.finish_random_image() && self.viewer_open
    }

    /// Closes the lightbox viewer, keeping the current selection and persisting any Loupe zoom tweaks.
    pub fn close_viewer(&mut self) {
        self.viewer_tap = crate::tap_debounce::TapDebounce::default();
        let was_loupe = self.viewer_loupe_active;
        self.end_crop_session();
        self.clear_comment_viewer_state();
        self.viewer_edit.eyedropper = false;
        self.viewer_edit.menu = None;
        self.viewer_open = false;
        self.viewer_loupe_active = false;
        self.viewer_loupe_hovering = false;
        if !self.any_viewer_open() {
            crate::viewer::edit::clear_grayscale_cache();
            crate::viewer::clear_font_preview_cache();
            self.reset_viewer_model3d_state();
        }
        if was_loupe {
            self.save_prefs();
        }
    }

    /// Returns adjacent item IDs around `id` up to `radius` on both sides (`+1, -1` first, then
    /// `+2, -2, +3, -3, ...`). Used by the single-slot generation-guarded `detail_worker` in
    /// [`Self::sync_selected_detail`] so neighbor preloading never spawns unbounded OS threads.
    pub fn viewer_neighbor_ids(&self, id: ItemId, radius: usize) -> Vec<(ItemId, bool)> {
        let Some(pos) = self.store.index_of(id) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(radius * 2);
        for d in 1..=radius {
            let high = d == 1;
            if let Some(p) = pos.checked_add(d)
                && let Some(nid) = self.store.id_at(p)
            {
                out.push((nid, high));
            }
            if let Some(p) = pos.checked_sub(d)
                && let Some(nid) = self.store.id_at(p)
            {
                out.push((nid, high));
            }
        }
        out
    }

    /// Triggers the generation-guarded detail worker (which also schedules background full-res
    /// neighbor preloads up to `prefs.viewer_preload_radius`) without spawning extra threads.
    pub fn prefetch_viewer_neighbors(&mut self) {
        if self.viewer_open {
            self.sync_selected_detail();
        }
    }

    /// Opens the unified Settings modal (`Ctrl+,`) on `tab`, closing transient popovers.
    pub fn open_settings(&mut self, tab: SettingsTab) {
        self.command_palette_open = false;
        self.quick_switcher.open = false;
        self.filter_popover_open = false;
        self.crumb_popover_open = false;
        self.search_autocomplete_open = false;
        self.pairing_modal_open = false;
        self.smart_folder_editor_open = false;
        self.smart_folder_clear_confirm = false;
        self.dialog = None;
        self.settings_tab = tab;
        self.settings_accent_hex_edit = TextEdit::new(&self.prefs.accent_hex);
        self.settings_bg_hex_edit = TextEdit::new(&self.prefs.custom_bg_hex);
        self.settings_surface_hex_edit = TextEdit::new(&self.prefs.custom_surface_hex);
        self.capturing_shortcut = None;
        if tab == SettingsTab::AutoTagging {
            self.refresh_wd3();
        } else if tab == SettingsTab::Plugins {
            crate::plugin_store_ui::ensure_loaded(self);
        } else if tab == SettingsTab::AutoFiling {
            self.reload_auto_filing_rules();
        } else if tab == SettingsTab::Backup {
            self.refresh_backups();
        }
        if !self.settings_open {
            // Whatever the last probe said may be long out of date: show "Checking" and probe now
            // rather than a stale light.
            self.mcp_status_probed = false;
            self.server_status_due = None;
        }
        self.settings_open = true;
        self.refresh_paired_devices();
        if tab == SettingsTab::AiModels
            && self.ai_ui.section == crate::ai_settings::AiSection::Local
        {
            self.refresh_ai_disk();
            self.refresh_siglip2();
        }
    }

    /// Opens Settings directly on AI Models → Local (where Image Text OCR controls live).
    pub fn open_ocr_settings(&mut self) {
        self.ai_ui.section = crate::ai_settings::AiSection::Local;
        self.open_settings(SettingsTab::AiModels);
    }

    /// Opens Settings directly on AI Models → Local (where Visual Search / SigLIP2 lives).
    pub fn open_siglip2_settings(&mut self) {
        self.ai_ui.section = crate::ai_settings::AiSection::Local;
        self.open_settings(SettingsTab::AiModels);
    }

    pub fn close_settings(&mut self) {
        self.auto_import.editor = Default::default();
        self.auto_import.confirm_remove = None;
        self.clear_ai_confirmations();
        self.capturing_shortcut = None;
        self.paired_device_confirm_revoke = None;
        self.pairing_modal_open = false;
        self.settings_open = false;
        self.settings_language_open = false;
        self.settings_filter_edit = TextEdit::default();
        self.prefs.save();
    }

    /// Configured UI language preference (`Locale::System` when unset).
    pub fn locale_preference(&self) -> phoenix_core::Locale {
        phoenix_core::Locale::from_preference(self.prefs.language.as_deref())
    }

    /// Effective concrete UI locale (with `Locale::System` resolved).
    pub fn locale(&self) -> phoenix_core::Locale {
        self.locale_preference().resolve()
    }

    /// Translates `key` in the active UI locale.
    pub fn tr<'a>(&self, key: &'a str) -> &'a str {
        phoenix_core::tr(self.locale(), key)
    }

    /// Translates `key` in the active UI locale with `{placeholder}` interpolation.
    pub fn tr_fmt(&self, key: &str, args: &[(&str, &str)]) -> String {
        phoenix_core::tr_fmt(self.locale(), key, args)
    }

    /// Updates and persists the UI language preference live.
    pub fn set_language(&mut self, locale: phoenix_core::Locale) {
        self.prefs.language = match locale {
            phoenix_core::Locale::System => None,
            concrete => Some(concrete.tag().to_string()),
        };
        self.settings_language_open = false;
        self.save_prefs();
        let resolved = self.locale();
        if let Some(lib) = &self.live_library {
            lib.set_ocr_language_prefs_only(&self.prefs.ai_models.ocr.languages, resolved);
            if self.waker.is_some() {
                self.refresh_ai_disk();
            } else {
                let _ = lib.refresh_ocr_environment();
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_SAVE_PREFS_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

impl DesktopState {
    pub fn save_prefs(&self) {
        #[cfg(test)]
        TEST_SAVE_PREFS_COUNT.with(|c| c.set(c.get() + 1));
        self.prefs.save();
    }

    /// Resets and returns how many times [`Self::save_prefs`] ran on this test thread.
    #[cfg(test)]
    pub fn take_save_prefs_count_for_test() -> u32 {
        TEST_SAVE_PREFS_COUNT.with(|c| c.replace(0))
    }

    pub fn apply_loaded_prefs(&mut self, mut prefs: DesktopPreferences) {
        prefs.repair_shortcut_conflicts();
        prefs.window_opacity = crate::window_pin::clamp_opacity(prefs.window_opacity);
        self.dark = prefs.dark;
        self.include_subfolders = prefs.include_subfolders;
        self.show_captions = prefs.show_captions;
        self.right_studio_split = true;
        self.subfolders_expanded = prefs.subfolders_expanded_default;
        self.subfolders_hidden = prefs.subfolders_hidden;
        self.settings_accent_hex_edit = TextEdit::new(&prefs.accent_hex);
        self.settings_bg_hex_edit = TextEdit::new(&prefs.custom_bg_hex);
        self.settings_surface_hex_edit = TextEdit::new(&prefs.custom_surface_hex);
        if !prefs.pairing_url_override.trim().is_empty() {
            self.pairing_custom_url = prefs.pairing_url_override.clone();
            self.pairing_url_edit = TextEdit::new(&self.pairing_custom_url);
        }
        if prefs.read_only_mode && !self.is_read_only() {
            self.cancel_originals();
        }
        self.extra.scope = prefs.search_scope;
        self.viewer_edit.background =
            crate::viewer::edit::StageBackground::from_viewer_bg(prefs.preview.background);
        self.prefs = prefs;
        if let Some(lib) = self.live_library.clone() {
            lib.set_read_only_mode(self.prefs.read_only_mode);
            lib.set_ocr_enabled(self.prefs.ai_models.ocr.enabled);
            lib.set_ocr_language_prefs_only(&self.prefs.ai_models.ocr.languages, self.locale());
            if self.waker.is_some() {
                self.refresh_ai_disk();
            }
            #[cfg(not(test))]
            if !self.prefs.read_only_mode {
                LiveLibrary::spawn_exif_backfill(&lib);
            }
        }
        self.spawn_ocr_backfill_if_allowed();
        self.spawn_siglip2_backfill_if_allowed();
    }

    /// Starts background SigLIP2 embedding backfill when the library is writable and SigLIP2 is ready.
    pub fn spawn_siglip2_backfill_if_allowed(&self) {
        if !cfg!(test)
            && !self.is_read_only()
            && self.siglip2_ready()
            && let Some(lib) = &self.live_library
        {
            let ai_rt = self.ai_rt.clone();
            let install = self.siglip2_install();
            let notify_rt = self.ai_rt.clone();
            let waker = self.waker.clone();
            LiveLibrary::spawn_siglip2_backfill(
                lib,
                true,
                move || Self::load_or_get_siglip2_engine(&ai_rt, install.clone()),
                move || {
                    notify_rt.lock().siglip2.backfill_dirty = true;
                    if let Some(w) = &waker {
                        w();
                    }
                },
            );
        }
    }

    /// Promotes visible viewport items (`ViewportNow`) and active folder items (`CurrentFolder`)
    /// ahead of background-idle items in the SigLIP2 embedding queue.
    pub fn enqueue_siglip2_viewport_and_folder(&self) {
        if self.is_read_only() || !self.siglip2_ready() {
            return;
        }
        let Some(lib) = &self.live_library else {
            return;
        };
        let snap = self.store.snapshot();
        if snap.ids.is_empty() {
            return;
        }
        let viewport_ids: Vec<ItemId> = snap.ids.iter().take(48).copied().map(ItemId).collect();
        if !viewport_ids.is_empty() {
            lib.enqueue_siglip2_items(
                &viewport_ids,
                phoenix_ai::scheduler::BackfillPriority::ViewportNow,
            );
        }
        if self.active_folder.is_some() && snap.ids.len() > 48 {
            let folder_ids: Vec<ItemId> = snap
                .ids
                .iter()
                .skip(48)
                .take(256)
                .copied()
                .map(ItemId)
                .collect();
            if !folder_ids.is_empty() {
                lib.enqueue_siglip2_items(
                    &folder_ids,
                    phoenix_ai::scheduler::BackfillPriority::CurrentFolder,
                );
            }
        }
        self.spawn_siglip2_backfill_if_allowed();
    }

    /// Current SigLIP2 indexing snapshot for AI Settings UI.
    pub fn siglip2_backfill_status(&self) -> crate::siglip2::backfill::Siglip2BackfillStatus {
        self.live_library
            .as_ref()
            .map(|lib| lib.siglip2_status())
            .unwrap_or_default()
    }

    /// Pauses or resumes background SigLIP2 embedding indexing.
    pub fn toggle_siglip2_paused(&mut self) {
        let Some(lib) = &self.live_library else {
            return;
        };
        let paused = !lib.siglip2_status().paused;
        lib.set_siglip2_paused(paused);
        if !paused {
            self.spawn_siglip2_backfill_if_allowed();
        }
    }

    /// Clears the library's SigLIP2 embedding index off the UI thread (blocked in Read-Only Mode).
    pub fn confirm_clear_siglip2_index(&mut self) {
        self.siglip2_clear_confirm = false;
        if self.is_locked() || self.reject_if_read_only("clear the visual search index") {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        self.cancel_semantic_search();
        let ai_rt = self.ai_rt.clone();
        let waker = self.waker.clone();
        let job = move || {
            let _ = lib.clear_siglip2_index();
            let mut shared = ai_rt.lock();
            shared.siglip2.backfill_dirty = true;
            shared.siglip2.backfill_restart_requested = true;
            drop(shared);
            if let Some(w) = waker {
                w();
            }
        };
        if self.waker.is_none() {
            job();
        } else {
            let _ = std::thread::Builder::new()
                .name("siglip2-clear-index".into())
                .spawn(job);
        }
    }

    /// Recomputes SigLIP2 eligible and visible-indexed counts for the currently unlocked folder
    /// set (inline in tests, off-thread in the desktop UI).
    pub fn refresh_siglip2_counts_async(&self) {
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let ai_rt = self.ai_rt.clone();
        let waker = self.waker.clone();
        let job = move || {
            let _ = lib.refresh_siglip2_counts();
            ai_rt.lock().siglip2.backfill_dirty = true;
            if let Some(w) = waker {
                w();
            }
        };
        if self.waker.is_none() {
            job();
        } else {
            let _ = std::thread::Builder::new()
                .name("siglip2-counts".into())
                .spawn(job);
        }
    }

    /// Flushes any unflushed SigLIP2 embeddings to the per-library sidecar on window close / exit.
    /// Strict no-op when Read-Only Mode is active or no embeddings are dirty.
    pub fn flush_siglip2_index_on_close(&self) {
        if let Some(lib) = &self.live_library
            && !self.is_read_only()
        {
            let _ = lib.flush_siglip2_index();
        }
    }

    /// Starts background OCR backfill when the library is writable and automatic OCR is enabled.
    pub fn spawn_ocr_backfill_if_allowed(&self) {
        self.start_ocr_worker(true);
    }

    fn start_ocr_worker(&self, scan: bool) {
        if !cfg!(test)
            && !self.is_read_only()
            && self.prefs.ai_models.ocr.enabled
            && let Some(lib) = &self.live_library
        {
            let inbox = Arc::clone(&self.aux_inbox);
            let waker = self.waker.clone();
            let mut last_refresh = std::time::Instant::now();
            let mut dirty = false;
            LiveLibrary::spawn_ocr_backfill(lib, scan, move |updated| {
                // Refresh inspector text immediately but give active searches time to finish.
                dirty |= updated.is_some();
                let refresh_search = dirty
                    && (updated.is_none() || last_refresh.elapsed() >= Duration::from_secs(2));
                if refresh_search {
                    last_refresh = std::time::Instant::now();
                    dirty = false;
                }
                let (item_id, text) = match updated {
                    Some((id, text)) => (Some(id), Some(text)),
                    None => (None, None),
                };
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::OcrUpdated {
                        manual: false,
                        refresh_search,
                        item_id,
                        text,
                        error: None,
                    });
                if let Some(waker) = &waker {
                    waker();
                }
            });
        }
    }

    /// Current OCR engine status and backfill progress for AI Settings and the Inspector.
    pub fn ocr_backfill_status(&self) -> crate::library::OcrBackfillStatus {
        #[cfg(test)]
        if let Some(ref overridden) = self.ocr_status_override {
            return overridden.clone();
        }
        if let Some(lib) = &self.live_library {
            lib.ocr_status()
        } else {
            let probed = self.ai_rt.lock().ocr_probe.clone();
            if let Some((avail, languages)) = probed {
                crate::library::OcrBackfillStatus {
                    enabled: self.prefs.ai_models.ocr.enabled,
                    probed: true,
                    available: avail.is_available(),
                    engine_label: avail.label().to_string(),
                    setup_hint: avail.setup_hint().map(ToString::to_string),
                    languages,
                    ..Default::default()
                }
            } else {
                crate::library::OcrBackfillStatus {
                    enabled: self.prefs.ai_models.ocr.enabled,
                    probed: false,
                    ..Default::default()
                }
            }
        }
    }

    /// Enables or disables automatic background OCR indexing and persists the preference.
    pub fn set_ocr_enabled(&mut self, enabled: bool) {
        self.prefs.ai_models.ocr.enabled = enabled;
        self.save_prefs();
        if let Some(lib) = &self.live_library {
            lib.set_ocr_enabled(enabled);
        }
        if enabled {
            self.spawn_ocr_backfill_if_allowed();
        }
    }

    /// Pauses or resumes background OCR indexing while keeping the preference enabled.
    pub fn toggle_ocr_paused(&mut self) {
        let Some(lib) = &self.live_library else {
            return;
        };
        let paused = !lib.ocr_status().paused;
        lib.set_ocr_paused(paused);
        if !paused {
            self.spawn_ocr_backfill_if_allowed();
        }
    }

    /// Re-queues all dead-lettered OCR jobs with fresh retry budgets and wakes the worker.
    pub fn retry_failed_ocr(&mut self) {
        if self.is_locked() || self.reject_if_read_only("retry failed OCR") {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            self.status_toast = Some("No library is open".to_string());
            return;
        };
        let status = lib.ocr_status();
        if !status.available {
            self.status_toast = Some(
                status
                    .setup_hint
                    .unwrap_or_else(|| "Local OCR engine is not available".to_string()),
            );
            return;
        }
        let retried = lib.retry_failed_ocr();
        if retried > 0 {
            if !self.prefs.ai_models.ocr.enabled {
                self.prefs.ai_models.ocr.enabled = true;
                self.save_prefs();
                lib.set_ocr_enabled(true);
            }
            self.start_ocr_worker(false);
            self.status_toast = Some(format!(
                "Retrying {retried} failed OCR {}",
                if retried == 1 { "image" } else { "images" }
            ));
        } else {
            self.status_toast = Some("No failed OCR items to retry".to_string());
        }
    }

    /// Opens inline confirmation for clearing cached OCR text and re-indexing the library.
    pub fn request_reindex_ocr(&mut self) {
        if self.is_locked() || self.reject_if_read_only("re-index OCR") {
            return;
        }
        self.clear_ai_confirmations();
        self.ai_ui.ocr_reindex_confirm = true;
    }

    /// Dismisses inline confirmation for re-indexing OCR.
    pub fn cancel_reindex_ocr(&mut self) {
        self.ai_ui.ocr_reindex_confirm = false;
    }

    /// Clears persisted `item_ocr` rows, refreshes cached progress counts, and starts a fresh
    /// background OCR scan when automatic OCR is enabled (honouring Read-Only Mode and
    /// locked-library guards). Runs off the UI thread when an interactive `waker` is present.
    pub fn confirm_reindex_ocr(&mut self) {
        self.ai_ui.ocr_reindex_confirm = false;
        if self.is_locked() || self.reject_if_read_only("re-index OCR") {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            self.status_toast = Some("No library is open".to_string());
            return;
        };
        let status = lib.ocr_status();
        if !status.available {
            self.status_toast = Some(
                status
                    .setup_hint
                    .unwrap_or_else(|| "Local OCR engine is not available".to_string()),
            );
            return;
        }
        if let Some(waker) = self.waker.clone() {
            let inbox = Arc::clone(&self.aux_inbox);
            let lib_db_path = lib.db_path.clone();
            self.status_toast = Some("Clearing OCR cache…".to_string());
            if let Err(e) = std::thread::Builder::new()
                .name("suzaku-ocr-reindex".into())
                .spawn(move || {
                    let result = lib.reindex_ocr().map_err(|e| e.to_string());
                    inbox.lock().unwrap_or_else(|e| e.into_inner()).push(
                        AuxDelivery::OcrReindexDone {
                            lib_db_path,
                            result,
                        },
                    );
                    waker();
                })
            {
                self.status_toast = Some(format!("Could not re-index OCR: {e}"));
            }
            return;
        }
        match lib.reindex_ocr() {
            Ok(_) => {
                if let Some(extra) = self.inspector_extra.as_mut() {
                    extra.ocr_text = None;
                    extra.ocr_indexed = false;
                }
                if self.prefs.ai_models.ocr.enabled {
                    self.spawn_ocr_backfill_if_allowed();
                    self.status_toast = Some("Cleared OCR cache — re-indexing library".to_string());
                } else {
                    self.status_toast = Some("Cleared OCR cache".to_string());
                }
            }
            Err(e) => {
                self.status_toast = Some(format!("Could not re-index OCR: {e}"));
            }
        }
    }

    /// Updates Linux Tesseract language pack preferences (`empty` = automatic detection) without
    /// clearing existing OCR rows.
    pub fn set_ocr_languages(&mut self, languages: Vec<String>) {
        let mut clean = Vec::new();
        for raw in languages {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !clean.iter().any(|c| c == trimmed) {
                clean.push(trimmed.to_string());
            }
        }
        self.prefs.ai_models.ocr.languages = clean;
        self.save_prefs();
        let locale = self.locale();
        if let Some(lib) = &self.live_library {
            lib.set_ocr_language_prefs_only(&self.prefs.ai_models.ocr.languages, locale);
            if self.waker.is_some() {
                self.refresh_ai_disk();
            } else {
                let _ = lib.refresh_ocr_environment();
            }
        } else if self.waker.is_some() {
            self.refresh_ai_disk();
        } else {
            use phoenix_ai::ocr::{NativeOcrEngine, OcrEngine};
            let engine = NativeOcrEngine::new();
            engine.set_language_preferences(&self.prefs.ai_models.ocr.languages, locale);
            let avail = engine.availability();
            let info = if avail.is_available() {
                engine.language_info()
            } else {
                None
            };
            self.ai_rt.lock().ocr_probe = Some((avail, info));
        }
    }

    /// Toggles a single Linux Tesseract language pack in [`OcrPrefs::languages`].
    pub fn toggle_ocr_language(&mut self, code: &str) {
        let code = code.trim();
        if code.is_empty() {
            return;
        }
        let mut next = self.prefs.ai_models.ocr.languages.clone();
        if let Some(pos) = next.iter().position(|c| c == code) {
            next.remove(pos);
        } else {
            next.push(code.to_string());
        }
        self.set_ocr_languages(next);
    }

    /// Forces a fresh on-device OCR extraction for `item_id` off the UI thread.
    /// Honours Read-Only Mode (`reject_if_read_only`).
    pub fn rerun_item_ocr(&mut self, item_id: ItemId) {
        if self.is_locked() || self.reject_if_read_only("re-run OCR") {
            return;
        }
        if self.ocr_running_item.is_some() {
            self.status_toast = Some("An image is already being scanned".to_string());
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            self.status_toast = Some("No library is open".to_string());
            return;
        };
        let status = lib.ocr_status();
        if !status.available {
            self.status_toast = Some(
                status
                    .setup_hint
                    .unwrap_or_else(|| "Local OCR engine is not available".to_string()),
            );
            return;
        }
        self.ocr_running_item = Some(item_id);
        let Some(waker) = self.waker.clone() else {
            // Headless tests run inline for determinism.
            let outcome = lib.run_ocr_for_item_now(item_id, true);
            self.ocr_running_item = None;
            match outcome {
                Ok(crate::library::ocr_backfill::OcrJobOutcome::Indexed { text, .. }) => {
                    if self.selected_item == Some(item_id)
                        && let Some(extra) = self.inspector_extra.as_mut()
                    {
                        extra.ocr_indexed = true;
                        extra.ocr_text = (!text.trim().is_empty()).then_some(text);
                    }
                    self.status_toast = Some("OCR extraction updated".to_string());
                }
                Ok(_) => {
                    self.status_toast = Some("OCR skipped for this item".to_string());
                }
                Err(e) => {
                    self.status_toast = Some(format!("OCR failed: {e}"));
                }
            }
            return;
        };
        let inbox = Arc::clone(&self.aux_inbox);
        let spawned = std::thread::Builder::new()
            .name("suzaku-ocr-rerun".into())
            .spawn(move || {
                let (text, error) = match lib.run_ocr_for_item_now(item_id, true) {
                    Ok(crate::library::ocr_backfill::OcrJobOutcome::Indexed { text, .. }) => {
                        (Some(text), None)
                    }
                    Ok(crate::library::ocr_backfill::OcrJobOutcome::EngineUnavailable(msg)) => {
                        (None, Some(msg))
                    }
                    Ok(crate::library::ocr_backfill::OcrJobOutcome::FailedTransient(msg)) => {
                        (None, Some(format!("OCR failed: {msg}")))
                    }
                    Ok(crate::library::ocr_backfill::OcrJobOutcome::Skipped) => (None, None),
                    Err(e) => (None, Some(format!("OCR failed: {e}"))),
                };
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::OcrUpdated {
                        manual: true,
                        refresh_search: text.is_some(),
                        item_id: Some(item_id),
                        text,
                        error,
                    });
                waker();
            });
        if spawned.is_err() {
            self.ocr_running_item = None;
            self.status_toast = Some("Could not start image text recognition".to_string());
        }
    }

    /// Returns the full folder ancestry chain `(Option<FolderId>, name, item_count)` from
    /// Library Root (`None`) down to the currently open folder, used by the Breadcrumb `…` hover
    /// path popover.
    pub fn full_folder_ancestry(&self) -> Vec<(Option<FolderId>, String, u32)> {
        let mut chain: Vec<(Option<FolderId>, String, u32)> = Vec::new();
        if let Some(active) = self.active_folder {
            let mut cursor = Some(active);
            let mut seen = HashSet::new();
            while let Some(id) = cursor {
                if chain.len() >= 64 || !seen.insert(id) {
                    break;
                }
                let Some(folder) = self.folder(id) else {
                    break;
                };
                chain.push((Some(folder.id), folder.name.clone(), folder.item_count));
                cursor = folder.parent_id;
            }
            chain.reverse();
        }
        let mut out = Vec::with_capacity(chain.len() + 1);
        out.push((None, "All Items".to_string(), self.total_items));
        out.extend(chain);
        out
    }

    /// Instant autocomplete suggestions for the live toolbar search input:
    /// - Prefix & substring matches on `tag_catalog` (e.g. `thigh` -> `thighhighs`, `black thighhighs`)
    /// - Prefix & substring matches on `folders` (with ancestor path)
    /// - Helpful search operators (`tag:`, `-tag:`, `rating:>=4`, `ext:mp4`, `is:untagged`, `is:fav`)
    pub fn search_autocomplete_suggestions(&self, raw_query: &str) -> Vec<SearchSuggestion> {
        let q = raw_query.trim();
        let needle = q.to_ascii_lowercase();
        let mut out = Vec::with_capacity(14);

        if needle.is_empty() {
            // Empty-focused suggestions: top popular tags + useful search operators.
            for tag in self.suggest_tags("", 4) {
                out.push(SearchSuggestion {
                    label: tag.name,
                    match_start: 0,
                    match_end: 0,
                    kind: SearchSuggestionKind::Tag {
                        id: tag.id,
                        group: tag.group,
                        count: tag.count.unwrap_or(0),
                    },
                });
            }
            for (op, hint) in [
                ("tag:", "Filter by tag name"),
                ("-tag:", "Exclude items with tag"),
                ("rating:>=4", "4★ and above"),
                ("ext:mp4", "Filter by file extension"),
                ("is:untagged", "Items with no tags"),
                ("is:fav", "Favorite items only"),
            ] {
                out.push(SearchSuggestion {
                    label: op.to_string(),
                    match_start: 0,
                    match_end: 0,
                    kind: SearchSuggestionKind::Operator {
                        insert: op.to_string(),
                        hint: hint.to_string(),
                    },
                });
            }
            return out;
        }

        // Strip leading `tag:` / `-tag:` / `#` prefix for tag lookup convenience.
        let tag_needle = needle
            .strip_prefix("-tag:")
            .or_else(|| needle.strip_prefix("tag:"))
            .or_else(|| needle.strip_prefix('#'))
            .unwrap_or(&needle);

        // 1. Tags (up to 6 best hits from the shared ranker: exact > prefix > word-start >
        // substring, most used first, empty tags included).
        if !tag_needle.is_empty() {
            for tag in self.suggest_tags(tag_needle, 6) {
                out.push(SearchSuggestion {
                    label: tag.name,
                    match_start: tag.match_start,
                    match_end: tag.match_end,
                    kind: SearchSuggestionKind::Tag {
                        id: tag.id,
                        group: tag.group,
                        count: tag.count.unwrap_or(0),
                    },
                });
            }
        }

        // 2. Folders (up to 4 best hits)
        if !needle.contains(':') {
            let mut scored_folders: Vec<(i32, usize, usize, usize)> = Vec::new();
            for (idx, folder) in self.folders.iter().enumerate() {
                let lower = folder.name.to_ascii_lowercase();
                if let Some(pos) = lower.find(&needle) {
                    let score = if lower == needle {
                        1000
                    } else if pos == 0 {
                        650 + if folder.pinned { 40 } else { 0 }
                    } else {
                        250 - (pos.min(100) as i32) + if folder.pinned { 40 } else { 0 }
                    };
                    scored_folders.push((score, pos, pos + needle.len(), idx));
                }
            }
            if scored_folders.len() > 64 {
                scored_folders.select_nth_unstable_by(16, |a, b| b.0.cmp(&a.0));
                scored_folders.truncate(24);
            }
            scored_folders.sort_by(|a, b| {
                b.0.cmp(&a.0).then_with(|| {
                    self.folders[b.3]
                        .item_count
                        .cmp(&self.folders[a.3].item_count)
                })
            });
            for (_, start, end, idx) in scored_folders.into_iter().take(4) {
                let folder = &self.folders[idx];
                let (s, e) =
                    if folder.name.is_char_boundary(start) && folder.name.is_char_boundary(end) {
                        (start, end)
                    } else {
                        (0, 0)
                    };
                let ancestors = self.folder_ancestor_path(folder.id);
                out.push(SearchSuggestion {
                    label: folder.name.clone(),
                    match_start: s,
                    match_end: e,
                    kind: SearchSuggestionKind::Folder {
                        id: folder.id,
                        ancestors,
                        count: folder.item_count,
                    },
                });
            }
        }

        // 3. Matching search operators (up to 3)
        let ops = [
            ("tag:", "Filter by tag name"),
            ("-tag:", "Exclude items with tag"),
            ("rating:>=4", "4★ and above"),
            ("rating:5", "5★ favorites"),
            ("ext:mp4", "Videos (MP4)"),
            ("ext:png", "PNG images"),
            ("is:untagged", "Items with no tags"),
            ("is:fav", "Favorite items only"),
            ("is:unseen", "Unseen items only"),
            ("has:gps", "Photos with GPS location"),
            ("-has:gps", "Items without GPS location"),
            ("bbox:", "Filter by GPS bounding box"),
        ];
        let mut added_ops = 0;
        for (op, hint) in ops {
            if op.contains(&needle) || hint.to_ascii_lowercase().contains(&needle) {
                out.push(SearchSuggestion {
                    label: op.to_string(),
                    match_start: 0,
                    match_end: 0,
                    kind: SearchSuggestionKind::Operator {
                        insert: op.to_string(),
                        hint: hint.to_string(),
                    },
                });
                added_ops += 1;
                if added_ops >= 3 {
                    break;
                }
            }
        }
        out
    }

    /// Applies an autocomplete suggestion selected via click, `Tab`, or `Enter`.
    pub fn apply_search_suggestion(&mut self, sug: &SearchSuggestion) {
        let negated = self.search_query.trim_start().starts_with("-tag:");
        match &sug.kind {
            SearchSuggestionKind::Tag { id, .. } => {
                let pred = if negated {
                    phoenix_core::TagPredicate::Not(*id)
                } else {
                    phoenix_core::TagPredicate::Has(*id)
                };
                if !self.filter.tags.contains(&pred) {
                    self.filter.tags.push(pred);
                }
                self.search_query.clear();
                self.search_edit = TextEdit::default();
                self.cancel_semantic_search();
                self.search_autocomplete_open = false;
                self.search_ac_index = 0;
                self.refresh_live_query();
            }
            SearchSuggestionKind::Folder { id, .. } => {
                self.search_query.clear();
                self.search_edit = TextEdit::default();
                self.cancel_semantic_search();
                self.search_autocomplete_open = false;
                self.search_ac_index = 0;
                self.open_folder_generic(*id);
            }
            SearchSuggestionKind::Operator { insert, .. } => match insert.as_str() {
                "is:untagged" => {
                    self.untagged_only = true;
                    self.search_query.clear();
                    self.search_edit = TextEdit::default();
                    self.cancel_semantic_search();
                    self.search_autocomplete_open = false;
                    self.refresh_live_query();
                }
                "is:fav" => {
                    self.filter.favourite_only = true;
                    self.search_query.clear();
                    self.search_edit = TextEdit::default();
                    self.cancel_semantic_search();
                    self.search_autocomplete_open = false;
                    self.refresh_live_query();
                }
                "is:unseen" => {
                    self.filter.unseen_only = true;
                    self.search_query.clear();
                    self.search_edit = TextEdit::default();
                    self.cancel_semantic_search();
                    self.search_autocomplete_open = false;
                    self.refresh_live_query();
                }
                "rating:>=4" => {
                    self.filter.min_rating = Some(4);
                    self.search_query.clear();
                    self.search_edit = TextEdit::default();
                    self.cancel_semantic_search();
                    self.search_autocomplete_open = false;
                    self.refresh_live_query();
                }
                "rating:5" => {
                    self.filter.min_rating = Some(5);
                    self.search_query.clear();
                    self.search_edit = TextEdit::default();
                    self.cancel_semantic_search();
                    self.search_autocomplete_open = false;
                    self.refresh_live_query();
                }
                "ext:mp4" => {
                    if !self.filter.extensions.iter().any(|e| e == "mp4") {
                        self.filter.extensions.push("mp4".to_string());
                    }
                    self.search_query.clear();
                    self.search_edit = TextEdit::default();
                    self.cancel_semantic_search();
                    self.search_autocomplete_open = false;
                    self.refresh_live_query();
                }
                "ext:png" => {
                    if !self.filter.extensions.iter().any(|e| e == "png") {
                        self.filter.extensions.push("png".to_string());
                    }
                    self.search_query.clear();
                    self.search_edit = TextEdit::default();
                    self.cancel_semantic_search();
                    self.search_autocomplete_open = false;
                    self.refresh_live_query();
                }
                prefix => {
                    self.search_query = prefix.to_string();
                    self.search_edit = TextEdit::new(prefix);
                    self.trigger_semantic_search();
                    self.search_autocomplete_open = true;
                    self.search_ac_index = 0;
                }
            },
        }
    }

    /// Records an applied change set on the undo stack.
    pub fn push_applied_change_set(&mut self, cs: ChangeSet) {
        self.applied_history.push(cs);
    }

    /// Pops the most recently applied change set (LIFO undo).
    pub fn pop_undo_change_set(&mut self) -> Option<ChangeSet> {
        self.applied_history.pop()
    }

    /// Expands a collapsed sidebar folder or collapses an expanded one.
    pub fn toggle_folder_expanded(&mut self, id: FolderId) {
        if !self.sidebar_expanded.remove(&id) {
            self.sidebar_expanded.insert(id);
        }
        self.touch_folder_rows();
    }

    /// Marks the sidebar's flattened folder rows stale. Call it after any in-place edit of
    /// `folders` (pin, create, rename, counts), `sidebar_expanded`, `sidebar_jump` or
    /// `folder_filter_query`. The sidebar cache also cross-checks the cheap parts of its key
    /// (vector identity and length, expanded set, filter text), so a missed call can only
    /// hide an in-place edit that changes neither.
    pub fn touch_folder_tree(&mut self) {
        self.folder_tree_revision = self.folder_tree_revision.wrapping_add(1);
        self.folder_data_revision = self.folder_data_revision.wrapping_add(1);
        self.folder_scrub.clear_all();
        self.prune_stale_folder_unlocks();
        self.invalidate_multi_meta();
        self.invalidate_board_item_cache();
    }

    /// Marks only the sidebar's flattened rows stale (a branch was expanded or collapsed); the
    /// folder index is untouched.
    pub fn touch_folder_rows(&mut self) {
        self.folder_tree_revision = self.folder_tree_revision.wrapping_add(1);
    }

    /// Runs `read` against the folder index, rebuilding it first when the folder tree changed.
    /// Drops the mutable borrow before invoking `read` so nested read-only lookups cannot panic.
    pub(crate) fn with_folder_index<R>(&self, read: impl FnOnce(&FolderIndex) -> R) -> R {
        let key = FolderIndexKey {
            revision: self.folder_data_revision,
            folders_ptr: self.folders.as_ptr() as usize,
            folders_len: self.folders.len(),
            first: self.folders.first().map(|f| f.id),
            last: self.folders.last().map(|f| f.id),
        };
        let needs_rebuild = self.folder_index.borrow().key.as_ref() != Some(&key);
        if needs_rebuild {
            let built = FolderIndex::build(key, &self.folders);
            *self.folder_index.borrow_mut() = built;
        }
        let index = self.folder_index.borrow();
        read(&index)
    }

    /// Pinned folder ids sorted by `(lowercase name, id)` (O(P), cached in [`FolderIndex`]).
    pub fn pinned_folder_ids(&self) -> Vec<FolderId> {
        self.with_folder_index(|index| index.pinned_sorted.clone())
    }

    /// Number of folders with unseen items (O(1), cached in [`FolderIndex`]).
    pub fn unseen_folder_count(&self) -> u32 {
        self.with_folder_index(|index| index.unseen_folder_count)
    }

    /// Direct child folders of `parent` (`None` = top level) in `folders` order.
    pub fn child_folders(&self, parent: Option<FolderId>) -> Vec<&Folder> {
        let positions: Vec<usize> = self.with_folder_index(|index| {
            index
                .children_by_parent
                .get(&parent)
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| index.folder_by_id.get(id).copied())
                        .collect()
                })
                .unwrap_or_default()
        });
        positions
            .into_iter()
            .filter_map(|position| self.folders.get(position))
            .collect()
    }

    /// The direct children of `parent` (`None` = top level) in `[` / `]` stepping order,
    /// `(sort_order, id)`. The folder bar's chips use this same order, so what the chips show
    /// is what the bracket keys step through.
    pub fn child_ring(&self, parent: Option<FolderId>) -> Vec<FolderId> {
        self.with_folder_index(|index| index.rings.get(&parent).cloned())
            .unwrap_or_default()
    }

    pub fn first_unseen_child(&self, parent: FolderId) -> Option<FolderId> {
        self.with_folder_index(|index| index.first_unseen.get(&parent).copied())
    }

    /// Match the Sets grid's fallback to all folders when there is no child ring.
    pub fn set_totals(&self) -> (u32, u32) {
        self.with_folder_index(|index| {
            if let Some(id) = self.active_folder
                && let Some(total) = index.child_items.get(&id)
            {
                return (index.rings[&Some(id)].len() as u32, *total);
            }
            (self.folders.len() as u32, index.all_folder_items)
        })
    }

    /// Card and collection counts never need an owned copy of the children.
    pub fn child_folder_count(&self, parent: FolderId) -> usize {
        self.with_folder_index(|index| index.rings.get(&Some(parent)).map_or(0, Vec::len))
    }

    /// The `[` / `]` stepping ring of `id`: the folders sharing its parent, by
    /// `(sort_order, id)`; always includes `id` itself. Empty when `id` is unknown.
    pub fn sibling_ring(&self, id: FolderId) -> Vec<FolderId> {
        let Some(parent) = self.folder(id).map(|f| f.parent_id) else {
            return Vec::new();
        };
        self.with_folder_index(|index| index.rings.get(&parent).cloned())
            .unwrap_or_default()
    }

    /// Previous, next, zero-based position and count for the grid navigator. A wide
    /// creator folder should never require copying or searching the whole ring on paint.
    pub fn sibling_navigation(&self, id: FolderId) -> Option<(FolderId, FolderId, usize, usize)> {
        self.with_folder_index(|index| {
            let &slot = index.folder_by_id.get(&id)?;
            let ring = index.rings.get(&self.folders.get(slot)?.parent_id)?;
            let &position = index.ring_positions.get(slot)?;
            let count = ring.len();
            if count < 2 || ring.get(position) != Some(&id) {
                return None;
            }
            Some((
                ring[(position + count - 1) % count],
                ring[(position + 1) % count],
                position,
                count,
            ))
        })
    }

    /// Stages `prompt` in the assistant composer, keeping the text model and the mirrored
    /// string in step (the caret lands at the end).
    pub fn set_assistant_input(&mut self, prompt: impl Into<String>) {
        let prompt = prompt.into();
        self.assistant_input.clone_from(&prompt);
        self.assistant_edit.replace_text(prompt);
    }

    /// Position of the primary selection in the list, if present.
    pub fn selected_item_index(&self) -> Option<usize> {
        self.selected_item.and_then(|id| self.store.index_of(id))
    }

    /// Looks a folder up by id in O(1) (through the folder index).
    pub fn folder(&self, id: FolderId) -> Option<&Folder> {
        let position = self.with_folder_index(|index| index.folder_by_id.get(&id).copied());
        // `folders` can be edited in place without a revision bump, so a hit is verified and a
        // miss falls back to a scan (misses are rare: an id that no longer exists).
        match position.and_then(|position| self.folders.get(position)) {
            Some(folder) if folder.id == id => Some(folder),
            _ => self.folders.iter().find(|f| f.id == id),
        }
    }

    /// The folder whose sibling ring defines the "creator" level for the
    /// active folder (D34 category → creator → set hierarchy): a set frames on
    /// its owning creator, a creator (or top-level folder) frames on itself.
    fn creator_frame(&self, id: FolderId) -> Option<FolderId> {
        let f = self.folder(id)?;
        match f.parent_id {
            Some(parent) if self.folder(parent).is_some_and(|p| p.parent_id.is_some()) => {
                Some(parent)
            }
            _ => Some(id),
        }
    }
}

/// Splits pasted clipboard text into existing local file paths and `http(s)://` URLs (one
/// per line or whitespace-separated; `file://` URIs and surrounding quotes are accepted).
pub fn parse_paste_targets(text: &str) -> (Vec<PathBuf>, Vec<String>) {
    let mut paths = Vec::new();
    let mut urls = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_matches(|c| c == '"' || c == '\'');
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            for token in line.split_whitespace() {
                let t = token.to_ascii_lowercase();
                if (t.starts_with("http://") || t.starts_with("https://"))
                    && !urls.iter().any(|u| u == token)
                {
                    urls.push(token.to_string());
                }
            }
            continue;
        }
        let raw = line.strip_prefix("file://").unwrap_or(line);
        let path = PathBuf::from(raw);
        if path.is_absolute() && path.exists() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    (paths, urls)
}

/// A safe file name for a downloaded URL: its last path segment (query stripped), or
/// `pasted-<n>` when it has none.
pub fn download_file_name(url: &str, index: usize) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let after_scheme = no_query
        .split_once("://")
        .map_or(no_query, |(_, rest)| rest);
    let last = after_scheme
        .split_once('/')
        .map(|(_, path)| path.rsplit('/').next().unwrap_or(""))
        .unwrap_or("");
    let cleaned: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches(['.', '_']).is_empty() {
        format!("pasted-{index}")
    } else {
        cleaned
    }
}

/// Downloads `urls` into a fresh temp directory (blocking; run off the UI thread). Each file
/// comes back with the URL it was downloaded from.
fn download_urls_to_temp(urls: &[String]) -> (Vec<(PathBuf, String)>, usize) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let dir = std::env::temp_dir().join(format!("suzaku-paste-{stamp}"));
    if std::fs::create_dir_all(&dir).is_err() {
        return (Vec::new(), urls.len());
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return (Vec::new(), urls.len());
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build();
    let Ok(client) = client else {
        return (Vec::new(), urls.len());
    };
    let mut paths = Vec::new();
    let mut failed = 0;
    const MAX_PASTE_BYTES: u64 = 100 * 1024 * 1024;
    for (index, url) in urls.iter().enumerate() {
        let fetched = rt.block_on(async {
            let mut resp = client.get(url).send().await.ok()?.error_for_status().ok()?;
            if resp
                .content_length()
                .is_some_and(|len| len > MAX_PASTE_BYTES)
            {
                return None;
            }
            let mut buf = Vec::new();
            while let Some(chunk) = resp.chunk().await.ok()? {
                if (buf.len() as u64).saturating_add(chunk.len() as u64) > MAX_PASTE_BYTES {
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }
            Some(buf)
        });
        let Some(bytes) = fetched else {
            failed += 1;
            continue;
        };
        let path = dir.join(format!("{index:03}-{}", download_file_name(url, index)));
        if std::fs::write(&path, &bytes).is_ok() {
            paths.push((path, url.clone()));
        } else {
            failed += 1;
        }
    }
    (paths, failed)
}

/// Extracts the decoded `url` query parameter from a `suzaku://pair?url=...` URI.
pub fn extract_pairing_url_param(uri: &str) -> Option<String> {
    link_parameter(uri, "url")
}

/// The code belongs to the server. Choosing another address for that same
/// server must not change the code or include the rest of the pairing URI.
pub(crate) fn pairing_access_code(uri: &str) -> Option<String> {
    link_parameter(uri, "token").filter(|code| !code.chars().any(char::is_whitespace))
}

/// The decoded value of `key` in a link's query.
pub(crate) fn link_parameter(uri: &str, key: &str) -> Option<String> {
    let query = uri.split('#').next()?.split_once('?')?.1;
    for part in query.split('&') {
        if let Some((k, v)) = part.split_once('=')
            && k.eq_ignore_ascii_case(key)
            && !v.is_empty()
        {
            return Some(percent_decode_simple(v));
        }
    }
    None
}

/// The mobile client uses an HTTP(S) origin. Reject paths, credentials, and URL parser
/// repairs that could make the phone send its access code somewhere else.
pub fn normalize_custom_pairing_url(raw: &str, default_port: u16) -> Option<String> {
    let raw = raw.trim();
    let (scheme, rest, bare) = match raw.split_once("://") {
        Some((s, rest)) if s.eq_ignore_ascii_case("http") => ("http", rest, false),
        Some((s, rest)) if s.eq_ignore_ascii_case("https") => ("https", rest, false),
        Some(_) => return None,
        None => ("http", raw, true),
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.contains(['/', '\\', '?', '#', '@', '%'])
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    // A bare host inherits the daemon port. An explicit scheme without a port uses its
    // standard port. Preserve explicit :80 and :443 even when the URL parser omits them.
    let (raw_host, port) = match authority.rsplit_once(':') {
        Some((host, digits)) if !authority.ends_with(']') => {
            if digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (host, Some(digits.parse::<u16>().ok()?))
        }
        _ => (authority, bare.then_some(default_port)),
    };
    if port == Some(0) {
        return None;
    }
    let url = reqwest::Url::parse(&format!("{scheme}://{authority}")).ok()?;
    let host = url.host_str()?;
    // URL parsing converts international names to ASCII and validates bracketed IPv6.
    // Disallow shortened, octal, or hexadecimal IPv4 spellings and match mobile's host syntax.
    if host.parse::<std::net::Ipv4Addr>().is_ok() && raw_host != host {
        return None;
    }
    if !host.starts_with('[')
        && (host.len() > 253
            || !host.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !host.ends_with(|c: char| c.is_ascii_alphanumeric())
            || host
                .split('.')
                .any(|label| label.is_empty() || label.len() > 63)
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
    {
        return None;
    }
    Some(match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// Rebuilds `base_uri` (`suzaku://pair?url=...&token=...&name=...`) replacing the target `url=`
/// with `custom_url` while preserving `token=` and `name=` intact.
pub fn rebuild_pairing_uri_with_url(base_uri: &str, custom_url: &str) -> Option<String> {
    let default_port = extract_pairing_url_param(base_uri)
        .and_then(|u| reqwest::Url::parse(&u).ok()?.port_or_known_default())
        .or_else(|| link_parameter(base_uri, "port")?.parse::<u16>().ok())
        .unwrap_or(47120);
    let normalized = normalize_custom_pairing_url(custom_url, default_port)?;
    let query = base_uri
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(""))
        .unwrap_or("");
    let mut token: Option<&str> = None;
    let mut name: Option<&str> = None;
    for part in query.split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        if k.eq_ignore_ascii_case("token") && !v.is_empty() {
            token = Some(v);
        } else if k.eq_ignore_ascii_case("name") && !v.is_empty() {
            name = Some(v);
        }
    }
    // Normalization emits only ASCII origin characters, none of which delimit query values.
    let mut out = format!("suzaku://pair?url={normalized}");
    if let Some(t) = token {
        out.push_str("&token=");
        out.push_str(t);
    }
    if let Some(n) = name {
        out.push_str("&name=");
        out.push_str(n);
    }
    Some(out)
}

/// Core navigation, rating, and dialog keys that are always fixed and cannot be shadowed by
/// custom shortcut bindings.
fn is_reserved_fixed_shortcut(chord: &KeyChord) -> bool {
    if chord.ctrl || chord.alt {
        return false;
    }
    if !chord.shift {
        matches!(
            chord.key.as_str(),
            "0" | "1"
                | "2"
                | "3"
                | "4"
                | "5"
                | "Left"
                | "Right"
                | "Up"
                | "Down"
                | "Home"
                | "End"
                | "PageUp"
                | "PageDown"
                | "Enter"
                | "Delete"
                | "Escape"
                | "Tab"
                | "J"
                | "K"
                | "["
                | "]"
                | "{"
                | "}"
                | "?"
                | ","
                | "."
                | "+"
                | "="
                | "-"
        )
    } else {
        matches!(chord.key.as_str(), "Left" | "Right" | "{" | "}")
    }
}

fn percent_decode_simple(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The database an Eagle library at `root` is adopted into: `<libraries_dir>/<slug>-<hash>/
/// suzaku.db`. Each adopted library gets its own folder (its thumbnail indexes, tile cache and
/// uploads live beside the database), and the hash of the full root path keeps two `.library`
/// folders with the same name apart.
pub fn adopted_db_for(
    root: &std::path::Path,
    libraries_dir: Option<&std::path::Path>,
) -> Option<PathBuf> {
    let dir = libraries_dir?;
    let stem = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = stem.strip_suffix(".library").unwrap_or(&stem);
    let mut slug: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "library" } else { slug };
    // FNV-1a of the root path: stable across runs and platforms (unlike `DefaultHasher`).
    let mut hash: u32 = 0x811c_9dc5;
    for b in root.to_string_lossy().as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    Some(dir.join(format!("{slug}-{hash:08x}")).join("suzaku.db"))
}

/// The first existing database among `candidates` whose `schema_meta.library_root` is `root`.
pub fn find_db_with_library_root(
    root: &std::path::Path,
    candidates: &[PathBuf],
) -> Option<PathBuf> {
    let want = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    candidates.iter().find_map(|db| {
        if !db.is_file() {
            return None;
        }
        let conn = rusqlite::Connection::open_with_flags(
            db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let stored: String = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'library_root'",
                [],
                |row| row.get(0),
            )
            .ok()?;
        let stored = PathBuf::from(stored.trim());
        let stored = std::fs::canonicalize(&stored).unwrap_or(stored);
        (stored == want).then(|| db.clone())
    })
}

/// The `suzaku-cli` (or legacy `phoenix-cli`) shipped beside the running Suzaku executable, if any.
fn sibling_cli_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidates: &[&str] = if cfg!(windows) {
        &["suzaku-cli.exe", "phoenix-cli.exe"]
    } else {
        &["suzaku-cli", "phoenix-cli"]
    };
    candidates
        .iter()
        .map(|name| exe.with_file_name(name))
        .find(|p| p.is_file())
}

/// The database to open for the Eagle library at `root`, on the adopt worker thread: the one the
/// library already carries (the open worker asks before restoring a snapshot), otherwise a
/// fresh adoption into `<root>/suzaku/` (internal SSD) or a local directory (removable, spinning
/// or network disk; see `phoenix_db::layout`). `fallback` is the local per-library database path.
fn adopt_or_find(
    cli: &std::path::Path,
    root: &std::path::Path,
    libraries_dir: Option<&std::path::Path>,
    fallback: PathBuf,
) -> Result<PathBuf, String> {
    if phoenix_db::layout::checked_manifest(root)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        // Let the normal launch worker resolve this computer's override
        // or offer a restore. The portable DB may intentionally be absent.
        return Ok(phoenix_db::layout::library_data_dir(root).join(phoenix_db::layout::DB_FILE));
    }
    let local_dir = fallback.parent().unwrap_or(std::path::Path::new("."));
    let _ = libraries_dir;
    let target = phoenix_db::layout::new_library_db(root, local_dir);
    run_cli_adopt(cli, &target, root).map(|()| target)
}

/// Runs `suzaku-cli --db <db> adopt <root>` (no console window on Windows).
fn run_cli_adopt(
    cli: &std::path::Path,
    db: &std::path::Path,
    root: &std::path::Path,
) -> Result<(), String> {
    if let Some(dir) = db.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let mut cmd = std::process::Command::new(cli);
    cmd.arg("--db")
        .arg(db)
        .arg("adopt")
        .arg("--link")
        .arg("--")
        .arg(root);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run suzaku-cli: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("suzaku-cli failed");
        Err(line.trim().to_string())
    }
}

/// An empty library adopted from a temporary Eagle `Cosplay.library` (it has a
/// `library_root`), for tests of the Eagle sync surfaces.
#[cfg(test)]
pub(crate) fn test_adopted_eagle_library(tag: &str) -> Arc<LiveLibrary> {
    let dir = std::env::temp_dir().join(format!("suzaku-eagle-sync-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let root = dir.join("Cosplay.library");
    std::fs::create_dir_all(root.join("images")).expect("images dir");
    let db_path = dir.join("phoenix.db");
    {
        let db = phoenix_db::PhoenixDb::open(&db_path).expect("open db");
        db.conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [root.to_string_lossy().as_ref()],
            )
            .expect("library_root");
    }
    Arc::new(LiveLibrary::open(&db_path).expect("open adopted library"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_viewer_resolves_an_original_path_once_per_item_including_misses() {
        let mut s = DesktopState::default();
        let id = ItemId(41);
        // A miss is remembered too: the item map changing underneath is not seen until expiry.
        assert_eq!(s.viewer_original_path(id), None);
        s.item_media_paths
            .insert(id, (PathBuf::from("/lib/a.png"), 0));
        assert_eq!(
            s.viewer_original_path(id),
            None,
            "negative result is cached"
        );
        assert_eq!(s.item_original_path(id), Some(PathBuf::from("/lib/a.png")));
        // A hit is cached as well.
        let other = ItemId(42);
        s.item_media_paths
            .insert(other, (PathBuf::from("/lib/b.png"), 0));
        assert_eq!(
            s.viewer_original_path(other),
            Some(PathBuf::from("/lib/b.png"))
        );
        s.item_media_paths.clear();
        assert_eq!(
            s.viewer_original_path(other),
            Some(PathBuf::from("/lib/b.png")),
            "answered from the viewer's cache, not re-resolved"
        );
        // An expired entry is resolved again.
        s.viewer_paths.borrow_mut().get_mut(&id).unwrap().0 -= VIEWER_PATH_TTL * 2;
        s.item_media_paths
            .insert(id, (PathBuf::from("/lib/a.png"), 0));
        assert_eq!(
            s.viewer_original_path(id),
            Some(PathBuf::from("/lib/a.png"))
        );
    }

    #[test]
    fn wheel_pixels_stay_pixels_while_the_stored_geometry_is_a_uniform_grid() {
        // A huge justified layout still packing: the stored geometry is the previous uniform
        // canvas (row pitch 220). A 100 px wheel step must move 100 px, not 100 rows.
        let mut s = DesktopState::default();
        assert!(!s.scroll_by_px(100.0), "nothing drawn yet: not handled");
        *s.scroll_geom.borrow_mut() = Some(ScrollGeom::Uniform {
            heading_h: 0.0,
            columns: 4,
            row_h: 220.0,
            items: 100_000,
            viewport_h: 800.0,
        });
        assert!(s.scroll_by_px(100.0));
        assert!((s.scroll_px() - 100.0).abs() < 0.5, "got {}", s.scroll_px());
        assert!(s.scroll_by_px(100.0));
        assert!((s.scroll_px() - 200.0).abs() < 0.5, "got {}", s.scroll_px());
        assert!(s.scroll_by_px(-500.0));
        assert_eq!(s.scroll_px(), 0.0, "clamped at the top");
    }

    use super::*;
    use phoenix_core::{ChangeSetId, ChangeSetState, ContentRating, EagleId, MediaKind};

    fn summary(id: u32) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: format!("item {id}"),
            ext: "png".into(),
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

    fn folder(id: u32, parent: Option<u32>, sort_order: i32) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: parent.map(FolderId),
            name: format!("folder {id}"),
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
    }

    fn change_set(id: u64) -> ChangeSet {
        ChangeSet {
            id: ChangeSetId(id),
            summary: format!("cs {id}"),
            actor: "test".into(),
            created_at_ms: 0,
            state: ChangeSetState::Applied,
            ops: Vec::new(),
        }
    }

    /// A state with items 0..6 and a category → creator → set tree:
    /// F1 (top) → C1/C2 (creators) → S1/S2/S3 (sets), F2 (top) → C3 → S4.
    fn tree_state() -> DesktopState {
        DesktopState {
            store: crate::item_store::ItemStore::from_items((0..6).map(summary).collect()),
            folders: vec![
                folder(100, None, 1),     // F1
                folder(101, None, 2),     // F2
                folder(10, Some(100), 1), // C1
                folder(11, Some(100), 2), // C2
                folder(12, Some(101), 1), // C3
                folder(1, Some(10), 2),   // S1
                folder(2, Some(10), 1),   // S2
                folder(3, Some(10), 3),   // S3
                folder(4, Some(12), 1),   // S4
            ],
            ..DesktopState::default()
        }
    }

    #[test]
    fn select_single_replaces_previous_selection() {
        let mut s = tree_state();
        s.toggle_select(ItemId(1));
        s.toggle_select(ItemId(3));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(1), ItemId(3)]));

        s.select_single(ItemId(2));
        assert_eq!(s.selected_item, Some(ItemId(2)));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(2)]));
    }

    #[test]
    fn toggle_select_adds_removes_and_reanchors() {
        let mut s = tree_state();
        s.toggle_select(ItemId(1));
        s.toggle_select(ItemId(2));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(1), ItemId(2)]));
        assert_eq!(s.selected_item, Some(ItemId(2)));

        s.toggle_select(ItemId(1));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(2)]));
        assert_eq!(s.selected_item, Some(ItemId(2)));

        s.toggle_select(ItemId(2));
        assert!(s.multi_selection.is_empty());
        assert_eq!(s.selected_item, None);
    }

    #[test]
    fn toggle_select_reanchors_primary_on_unselect() {
        let mut s = tree_state();
        s.select_range(ItemId(0), ItemId(3));
        assert_eq!(s.selected_item, Some(ItemId(3)));

        s.toggle_select(ItemId(3));
        assert_eq!(
            s.multi_selection,
            HashSet::from([ItemId(0), ItemId(1), ItemId(2)])
        );
        assert_eq!(s.selected_item, Some(ItemId(0)));
    }

    #[test]
    fn select_range_covers_inclusive_window_order() {
        let mut s = tree_state();
        s.select_range(ItemId(1), ItemId(4));
        assert_eq!(
            s.multi_selection,
            HashSet::from([ItemId(1), ItemId(2), ItemId(3), ItemId(4)])
        );
        assert_eq!(s.selected_item, Some(ItemId(4)));

        s.select_range(ItemId(4), ItemId(2));
        assert_eq!(
            s.multi_selection,
            HashSet::from([ItemId(2), ItemId(3), ItemId(4)])
        );
        assert_eq!(s.selected_item, Some(ItemId(2)));

        s.select_range(ItemId(5), ItemId(5));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(5)]));
    }

    #[test]
    fn select_range_falls_back_when_endpoint_outside_window() {
        let mut s = tree_state();
        s.select_range(ItemId(1), ItemId(999));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(1)]));
        assert_eq!(s.selected_item, Some(ItemId(1)));

        s.select_range(ItemId(999), ItemId(2));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(2)]));
        assert_eq!(s.selected_item, Some(ItemId(2)));
    }

    #[test]
    fn clear_selection_empties_selection_and_detail() {
        let mut s = tree_state();
        s.open_viewer(ItemId(2));
        s.selected_item_detail = Some(Item {
            id: ItemId(2),
            eagle_id: EagleId("eagle-2".into()),
            name: "item 2".into(),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: Vec::new(),
            tags: Vec::new(),
            palettes: Vec::new(),
            eagle_extra_json: None,
        });
        assert!(s.selected_item_detail.is_some());

        s.clear_selection();
        assert!(s.multi_selection.is_empty());
        assert_eq!(s.selected_item, None);
        assert_eq!(s.selected_item_detail, None);
    }

    #[test]
    fn select_next_item_steps_forward_and_clamps() {
        let mut s = tree_state();
        s.select_next_item();
        assert_eq!(s.selected_item, Some(ItemId(0)));
        s.select_next_item();
        assert_eq!(s.selected_item, Some(ItemId(1)));
        for _ in 0..10 {
            s.select_next_item();
        }
        assert_eq!(s.selected_item, Some(ItemId(5)));

        s.set_window_items(Vec::new());
        s.selected_item = None;
        s.select_next_item();
        assert_eq!(s.selected_item, None);
    }

    #[test]
    fn select_prev_item_steps_backward_and_clamps() {
        let mut s = tree_state();
        s.select_prev_item();
        assert_eq!(s.selected_item, Some(ItemId(5)));
        s.select_prev_item();
        assert_eq!(s.selected_item, Some(ItemId(4)));
        for _ in 0..10 {
            s.select_prev_item();
        }
        assert_eq!(s.selected_item, Some(ItemId(0)));
    }

    #[test]
    fn bracket_stepping_moves_between_sibling_sets_with_wrap() {
        let mut s = tree_state();
        s.active_folder = Some(FolderId(1)); // S1 (sort_order 2); ring: S2, S1, S3
        s.next_set();
        assert_eq!(s.active_folder, Some(FolderId(3))); // S3
        s.next_set();
        assert_eq!(s.active_folder, Some(FolderId(2))); // wrap to S2
        s.next_set();
        assert_eq!(s.active_folder, Some(FolderId(1))); // back to S1

        s.prev_set();
        assert_eq!(s.active_folder, Some(FolderId(2))); // S2
        s.prev_set();
        assert_eq!(s.active_folder, Some(FolderId(3))); // wrap to S3
        s.prev_set();
        assert_eq!(s.active_folder, Some(FolderId(1))); // back to S1
    }

    #[test]
    fn bracket_stepping_order_follows_sort_order() {
        let mut s = tree_state();
        s.active_folder = Some(FolderId(2)); // S2 (sort_order 1) is first in the ring
        s.prev_set();
        assert_eq!(s.active_folder, Some(FolderId(3))); // wrap to S3 (sort_order 3)
        s.prev_set();
        assert_eq!(s.active_folder, Some(FolderId(1))); // S1 (sort_order 2)
        s.prev_set();
        assert_eq!(s.active_folder, Some(FolderId(2))); // back to S2
    }

    #[test]
    fn set_stepping_at_the_root_opens_the_first_or_last_top_level_folder() {
        let mut s = tree_state();
        s.next_set();
        assert_eq!(s.active_folder, Some(FolderId(100))); // F1: first top-level folder
        assert_eq!(
            s.active_view,
            ActiveView::SetDetail,
            "opened as a folder, not by a bare id"
        );
        let mut s = tree_state();
        s.prev_set();
        assert_eq!(s.active_folder, Some(FolderId(101))); // F2: last top-level folder
        assert_eq!(s.active_view, ActiveView::SetDetail);
        assert!(s.sidebar_expanded.contains(&FolderId(101)));
        assert!(s.can_navigate_back(), "history records the step");
    }

    #[test]
    fn shift_bracket_stepping_moves_between_creators() {
        let mut s = tree_state();
        s.active_folder = Some(FolderId(1)); // S1 under creator C1
        s.next_creator();
        assert_eq!(s.active_folder, Some(FolderId(11))); // C2
        s.next_creator();
        assert_eq!(s.active_folder, Some(FolderId(10))); // wrap to C1
        s.prev_creator();
        assert_eq!(s.active_folder, Some(FolderId(11))); // C2

        s.active_folder = Some(FolderId(11)); // C2 itself is a creator
        s.next_creator();
        assert_eq!(s.active_folder, Some(FolderId(10))); // C1 (wrap)

        s.active_folder = Some(FolderId(100)); // F1 top-level
        s.next_creator();
        assert_eq!(s.active_folder, Some(FolderId(101))); // F2
    }

    #[test]
    fn set_grid_columns_clamps_and_syncs_viewport() {
        let mut s = DesktopState::default();
        s.set_grid_columns(1);
        assert_eq!(s.grid_columns, 2);
        assert_eq!(s.viewport.columns, 2);

        s.set_grid_columns(50);
        assert_eq!(s.grid_columns, 10);
        assert_eq!(s.viewport.columns, 10);

        s.set_grid_columns(6);
        assert_eq!(s.grid_columns, 6);
        assert_eq!(s.viewport.columns, 6);
    }

    #[test]
    fn set_grid_columns_preserves_item_under_viewport_top_edge() {
        let mut s = DesktopState {
            layout_mode: LayoutMode::Grid,
            ..DesktopState::default()
        };
        s.viewport.total_items = 1000;
        s.viewport.columns = 8;
        s.viewport.row_height = 100.0;
        s.viewport.first_row = 5;
        s.viewport.sub_row_offset = 50.0; // halfway into row 5 -> item 44

        s.set_grid_columns(10);
        assert_eq!(s.viewport.columns, 10);
        // Item 44 sits in row 4 at 40% of its height.
        assert_eq!(s.viewport.first_row, 4);
        assert!((s.viewport.sub_row_offset - 40.0).abs() < 0.001);
    }

    #[test]
    fn set_grid_columns_keeps_the_pixel_scroll_offset_in_justified_mode() {
        let mut s = DesktopState {
            layout_mode: LayoutMode::Justified,
            ..DesktopState::default()
        };
        s.viewport.total_items = 1000;
        s.viewport.columns = 8;
        s.viewport.row_height = 100.0;
        s.viewport.first_row = 5;
        s.viewport.sub_row_offset = 50.0;

        s.set_grid_columns(10);
        assert_eq!(s.grid_columns, 10);
        assert_eq!(s.viewport.columns, 10);
        // Rescaling by 8 / 10 would have dropped this to row 4; the pixel offset stays.
        assert_eq!(s.viewport.first_row, 5);
        assert_eq!(s.viewport.sub_row_offset, 50.0);

        s.set_grid_columns(2);
        assert_eq!(s.viewport.first_row, 5);
        assert_eq!(s.viewport.sub_row_offset, 50.0);
    }

    #[test]
    fn set_grid_columns_reclamps_scrolled_viewport_past_last_row() {
        let mut s = DesktopState {
            layout_mode: LayoutMode::Grid,
            store: crate::item_store::ItemStore::from_items((0..800).map(summary).collect()),
            ..DesktopState::default()
        };
        s.viewport.total_items = 800;
        s.viewport.columns = 6;
        s.viewport.row_height = 100.0;
        s.viewport.viewport_height = 820.0;
        s.viewport.first_row = 120; // deep scroll: beyond the 80-row 10-col layout
        s.viewport.sub_row_offset = 0.0;

        s.set_grid_columns(10);
        assert_eq!(s.viewport.columns, 10);
        let (max_row, _) = s.viewport.max_scroll_position();
        assert!(s.viewport.first_row <= max_row);
        let (start, end) = s.viewport.visible_item_range(2);
        assert!(
            start < end,
            "viewport must keep visible items, got ({start}, {end})"
        );
    }

    #[test]
    fn set_grid_columns_falls_back_to_top_level_total_when_viewport_unwired() {
        let mut s = DesktopState {
            layout_mode: LayoutMode::Grid,
            total_items: 800, // only the top-level library count is set
            ..DesktopState::default()
        };
        s.viewport.columns = 6;
        s.viewport.row_height = 100.0;
        s.viewport.viewport_height = 820.0;
        s.viewport.first_row = 120;
        s.viewport.sub_row_offset = 0.0;

        s.set_grid_columns(10);
        assert_eq!(s.viewport.columns, 10);
        // 800 items / 10 cols = 80 rows; deep scroll survives the zoom instead
        // of snapping back to the top while the viewport count is unwired.
        assert_eq!(s.viewport.first_row, 71);
        assert_eq!(s.viewport.sub_row_offset, 80.0);
    }

    #[test]
    fn bracket_stepping_scales_to_large_folder_trees() {
        let mut s = DesktopState {
            // 50k top-level folders with duplicate sort orders; naive per-key
            // folder lookups would make each step quadratic (W3-04 scale).
            folders: (0..50_000u32)
                .map(|i| folder(i, None, (i % 7) as i32))
                .collect(),
            ..DesktopState::default()
        };

        let start = std::time::Instant::now();
        s.next_set();
        assert_eq!(s.active_folder, Some(FolderId(0))); // (sort_order 0, id 0) first
        assert_eq!(s.active_view, ActiveView::SetDetail);
        for _ in 0..100 {
            s.next_set();
        }
        assert!(s.active_folder.is_some());
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < 15_000,
            "100 steps over 50k folders took {elapsed:?}"
        );
    }

    #[test]
    fn viewer_open_selects_item_and_close_keeps_selection() {
        let mut s = tree_state();
        s.open_viewer(ItemId(2));
        assert!(s.viewer_open);
        assert_eq!(s.selected_item, Some(ItemId(2)));
        assert_eq!(s.multi_selection, HashSet::from([ItemId(2)]));

        s.close_viewer();
        assert!(!s.viewer_open);
        assert_eq!(s.selected_item, Some(ItemId(2)));
    }

    #[test]
    fn undo_stack_pops_in_lifo_order() {
        let mut s = DesktopState::default();
        assert_eq!(s.pop_undo_change_set(), None);

        s.push_applied_change_set(change_set(1));
        s.push_applied_change_set(change_set(2));
        s.push_applied_change_set(change_set(3));

        assert_eq!(
            s.pop_undo_change_set().map(|cs| cs.id),
            Some(ChangeSetId(3))
        );
        assert_eq!(
            s.pop_undo_change_set().map(|cs| cs.id),
            Some(ChangeSetId(2))
        );
        assert_eq!(
            s.pop_undo_change_set().map(|cs| cs.id),
            Some(ChangeSetId(1))
        );
        assert_eq!(s.pop_undo_change_set(), None);
        assert!(s.applied_history.is_empty());
    }

    #[test]
    fn toggle_methods_flip_their_flags() {
        let mut s = DesktopState::default();
        assert!(s.dark);
        s.toggle_theme();
        assert!(!s.dark);

        assert!(s.inspector_open);
        s.toggle_inspector();
        assert!(!s.inspector_open);
        s.toggle_inspector();
        assert!(s.inspector_open);

        assert!(!s.assistant_open);
        s.toggle_assistant();
        assert!(s.assistant_open);

        assert!(!s.command_palette_open);
        s.toggle_command_palette();
        assert!(s.command_palette_open);
        s.toggle_command_palette();
        assert!(!s.command_palette_open);
    }

    #[test]
    fn toggle_folder_expanded_expands_and_collapses() {
        let mut s = DesktopState::default();
        assert!(!s.sidebar_expanded.contains(&FolderId(10)));
        s.toggle_folder_expanded(FolderId(10));
        assert!(s.sidebar_expanded.contains(&FolderId(10)));
        s.toggle_folder_expanded(FolderId(10));
        assert!(!s.sidebar_expanded.contains(&FolderId(10)));
    }

    // ── Generic folders, navigation history, duplicates, smart folders ─────────────────

    fn live_state(tag: &str) -> (DesktopState, PathBuf) {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let boot = lib.bootstrap().expect("bootstrap");
        let state = DesktopState {
            live_library: Some(Arc::new(lib)),
            folders: boot.folders,
            folder_meta: boot.folder_meta,
            total_items: boot.total_items,
            ..DesktopState::default()
        };
        (state, dir)
    }

    #[test]
    fn failed_db_write_leaves_ui_untouched_and_shows_toast() {
        let (mut s, dir) = live_state("write-fail");
        s.active_view = ActiveView::AllItems;
        s.refresh_live_query();
        let id = s.store.get(0).unwrap().id;
        s.selected_item = Some(id);
        s.sync_selected_detail();
        let (rating, fav) = (
            s.store.get(0).unwrap().rating,
            s.store.get(0).unwrap().favourite,
        );
        let before_name = s.store.get(0).unwrap().name.clone();
        let total = s.total_items;
        // Make every write to `items` fail from a second connection.
        rusqlite::Connection::open(dir.join("phoenix.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER no_writes BEFORE UPDATE ON items
                 BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();
        s.status_toast = None;
        s.apply_item_rating(id, 4);
        assert_eq!(
            s.store.get(0).unwrap().rating,
            rating,
            "rating must not change"
        );
        assert_eq!(s.selected_item_detail.as_ref().unwrap().rating, rating);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Could not save: ")
        );
        s.status_toast = None;
        s.apply_item_favourite(id, !fav);
        assert_eq!(s.store.get(0).unwrap().favourite, fav);
        assert!(s.status_toast.is_some());
        s.status_toast = None;
        s.apply_item_rename(id, "new name".into());
        assert_eq!(s.store.get(0).unwrap().name, before_name);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Could not save")
        );
        s.status_toast = None;
        s.apply_item_trash(id);
        assert!(s.store.resident().any(|i| i.id == id), "still listed");
        assert_eq!(s.total_items, total);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Could not save")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn live_query_error_surfaces_a_toast() {
        let mut s = DesktopState::default();
        s.finish_snapshot(Err("disk on fire".into()));
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Library query failed: disk on fire")
        );
    }

    #[test]
    fn prewarm_plan_runs_only_what_is_missing_and_at_a_bounded_pace() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut shared = PrewarmShared::default();
        // Nothing warm yet: the views and a full pool.
        assert_eq!(
            shared.plan(10, now),
            PrewarmPlan::Run {
                views: true,
                want: PrewarmShared::RANDOM_POOL
            }
        );
        // A job is in flight: the worker wakes the UI when it ends.
        shared.running = true;
        assert_eq!(shared.plan(10, now), PrewarmPlan::Idle);
        shared.running = false;
        // The views and the pool are warm: nothing to do, at this stamp and, within the window,
        // at the next one too (every edit moves the stamp).
        shared.views = Some((10, now));
        shared.pool = (1..=PrewarmShared::RANDOM_POOL as u32)
            .map(FolderId)
            .collect();
        assert_eq!(shared.plan(10, now), PrewarmPlan::Idle);
        assert_eq!(
            shared.plan(11, now + Duration::from_secs(5)),
            PrewarmPlan::Idle
        );
        // Past the window a moved stamp warms the views again.
        assert_eq!(
            shared.plan(11, now + PrewarmShared::VIEWS_EVERY),
            PrewarmPlan::Run {
                views: true,
                want: 0
            }
        );
        // A click took one folder from the pool: refill exactly one, but not faster than the pace.
        shared.pool.pop();
        shared.last_submit = Some(now);
        assert_eq!(
            shared.plan(10, now + Duration::from_millis(300)),
            PrewarmPlan::Wait(PrewarmShared::RETRY - Duration::from_millis(300))
        );
        assert_eq!(
            shared.plan(10, now + PrewarmShared::RETRY),
            PrewarmPlan::Run {
                views: false,
                want: 1
            }
        );
        // Too few eligible folders for the pool: not retried until the stamp moves.
        shared.exhausted = Some(10);
        assert_eq!(
            shared.plan(10, now + PrewarmShared::RETRY),
            PrewarmPlan::Idle
        );
        assert_eq!(
            shared.plan(12, now + PrewarmShared::RETRY),
            PrewarmPlan::Run {
                views: false,
                want: 1
            }
        );
    }

    #[test]
    fn the_prewarm_pace_backs_off_while_the_catalog_stays_stale_and_resets_when_fresh() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut shared = PrewarmShared::default();
        let paces: Vec<u64> = (0..8)
            .map(|failures| {
                shared.failures = failures;
                shared.pace().as_secs()
            })
            .collect();
        assert_eq!(
            paces,
            vec![1, 2, 4, 8, 16, 30, 30, 30],
            "doubles, capped at 30 s"
        );
        // The plan waits for that pace after the last job.
        shared.failures = 3;
        shared.last_submit = Some(now);
        assert_eq!(
            shared.plan(1, now + Duration::from_secs(2)),
            PrewarmPlan::Wait(Duration::from_secs(6))
        );
        assert_eq!(
            shared.plan(1, now + Duration::from_secs(8)),
            PrewarmPlan::Run {
                views: true,
                want: PrewarmShared::RANDOM_POOL
            }
        );
        // The production job counts a stale catalog as a failure and a fresh one resets it.
        let (lib, dir) = crate::library::tests::seeded_library("prewarm-backoff");
        let shared = Mutex::new(PrewarmShared::default());
        let job = PrewarmJob {
            views: true,
            want: 2,
            stamp: 1,
            exclude: None,
            base_sort: (SortKey::CreatedAt, SortDir::Desc),
            overrides: HashMap::new(),
            include_subfolders: true,
        };
        let never = || false;
        for expected in 1..=3 {
            run_prewarm(&lib, &shared, &job, &never);
            assert_eq!(
                shared.lock().unwrap().failures,
                expected,
                "cold catalog: stale again"
            );
        }
        crate::library::tests::install_catalog(&lib);
        run_prewarm(&lib, &shared, &job, &never);
        assert_eq!(
            shared.lock().unwrap().failures,
            0,
            "a fresh catalog resets the backoff"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folders_that_cannot_be_warmed_never_enter_the_pool() {
        // Manual folder order answers from SQLite only: every folder is skipped, none is warm.
        let (lib, dir) = crate::library::tests::seeded_library("prewarm-skipped");
        crate::library::tests::install_catalog(&lib);
        let shared = Mutex::new(PrewarmShared::default());
        let job = PrewarmJob {
            views: true,
            want: PrewarmShared::RANDOM_POOL,
            stamp: 4,
            exclude: None,
            base_sort: (SortKey::ManualFolderOrder, SortDir::Desc),
            overrides: HashMap::new(),
            include_subfolders: false,
        };
        run_prewarm(&lib, &shared, &job, &|| false);
        let shared = shared.lock().unwrap();
        assert!(
            shared.views.is_some(),
            "the sidebar views do not use manual order"
        );
        assert!(
            shared.pool.is_empty(),
            "skipped folders are not recorded as warm"
        );
        assert_eq!(shared.exhausted, Some(4), "and not retried at this stamp");
        assert_eq!(shared.failures, 0, "a fresh catalog is not a failure");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_prewarm_cancel_check_follows_the_library_generation() {
        let cancel = library_cancel(current_library_generation());
        LIBRARY_GENERATION.fetch_add(1, Ordering::SeqCst);
        assert!(cancel(), "a library switch cancels a job started before it");
        // The production job body honours it before touching anything.
        let (lib, dir) = crate::library::tests::seeded_library("prewarm-cancel");
        crate::library::tests::install_catalog(&lib);
        let shared = Mutex::new(PrewarmShared::default());
        let job = PrewarmJob {
            views: true,
            want: 3,
            stamp: 1,
            exclude: None,
            base_sort: (SortKey::CreatedAt, SortDir::Desc),
            overrides: HashMap::new(),
            include_subfolders: true,
        };
        run_prewarm(&lib, &shared, &job, &cancel);
        let shared = shared.lock().unwrap();
        assert!(shared.views.is_none() && shared.pool.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_prewarm_job_records_progress_only_against_a_fresh_catalog() {
        let (lib, dir) = crate::library::tests::seeded_library("prewarm-job");
        let shared = Mutex::new(PrewarmShared::default());
        let never = || false;
        let mut overrides = HashMap::new();
        overrides.insert(
            FolderId(6),
            SortOrder {
                key: SortKey::Name,
                dir: SortDir::Asc,
            },
        );
        let job = PrewarmJob {
            views: true,
            want: PrewarmShared::RANDOM_POOL,
            stamp: 7,
            exclude: Some(FolderId(1)),
            base_sort: (SortKey::CreatedAt, SortDir::Desc),
            overrides,
            include_subfolders: true,
        };
        // Cold catalog: nothing warmed, nothing recorded, so the next poll retries.
        run_prewarm(&lib, &shared, &job, &never);
        assert!(shared.lock().unwrap().views.is_none() && shared.lock().unwrap().pool.is_empty());
        assert_eq!(
            job.folder_query(FolderId(6)).sort_key,
            SortKey::Name,
            "a folder warms with its own saved sort"
        );
        assert_eq!(job.folder_query(FolderId(3)).sort_key, SortKey::CreatedAt);
        // Fresh: the views are recorded and the pool holds warmed folders, not the open one.
        crate::library::tests::install_catalog(&lib);
        run_prewarm(&lib, &shared, &job, &never);
        {
            let done = shared.lock().unwrap();
            assert_eq!(done.views.map(|(stamp, _)| stamp), Some(7));
            // Folders 3, 6, 7, 8, 9 hold items (1 is the open one): five, one short of the pool.
            let mut pool: Vec<u32> = done.pool.iter().map(|f| f.0).collect();
            pool.sort_unstable();
            assert_eq!(pool, vec![3, 6, 7, 8, 9]);
            assert_eq!(
                done.exhausted,
                Some(7),
                "fewer eligible folders than the pool size"
            );
        }
        // Stale (a foreign commit): a second run neither reads the catalog nor records anything.
        let other = rusqlite::Connection::open(lib.db_path_for_test()).unwrap();
        other
            .execute("UPDATE items SET name = 'x' WHERE id = 1", [])
            .unwrap();
        let before = shared.lock().unwrap().views;
        let stale_job = PrewarmJob { stamp: 8, ..job };
        run_prewarm(&lib, &shared, &stale_job, &never);
        assert_eq!(shared.lock().unwrap().views, before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn poll_prewarm_starts_a_worker_only_with_a_catalog_and_does_not_block() {
        let (mut s, dir) = live_state("poll-prewarm");
        let lib = s.live_library.clone().unwrap();
        s.waker = Some(Arc::new(|| {}));
        // No catalog yet: the poll asks to come back, and starts nothing.
        assert_eq!(s.poll_prewarm(), Some(PrewarmShared::RETRY));
        assert!(!s.prewarm.lock().unwrap().running);
        crate::library::tests::install_catalog(&lib);
        // The shared progress is held (the worker adding to it): the UI thread does not wait.
        {
            let progress = Arc::clone(&s.prewarm);
            let _held = progress.lock().unwrap();
            let started = std::time::Instant::now();
            assert_eq!(
                s.poll_prewarm(),
                Some(std::time::Duration::from_millis(100))
            );
            assert!(started.elapsed() < std::time::Duration::from_millis(50));
        }
        assert_eq!(s.poll_prewarm(), None, "a job was started");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while s.prewarm.lock().unwrap().running && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let shared = s.prewarm.lock().unwrap();
        assert!(
            !shared.running && shared.views.is_some(),
            "the views were warmed"
        );
        assert!(!shared.pool.is_empty(), "and the random pool filled");
        drop(shared);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn interactive_queries_run_off_thread_and_stale_results_are_dropped() {
        use std::sync::atomic::AtomicUsize;
        let (mut s, dir) = live_state("async-query");
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        s.waker = Some(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        s.active_view = ActiveView::AllItems;
        s.refresh_live_query();
        assert!(s.loading_query, "in flight");
        assert!(s.store.is_empty(), "nothing applied synchronously");
        // Supersede it, then wait for the newest result to arrive.
        s.search_query = "item1".to_string();
        s.refresh_live_query();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while s.loading_query && std::time::Instant::now() < deadline {
            s.drain_live_query();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!s.loading_query, "newest query delivered");
        assert!(wakes.load(Ordering::SeqCst) >= 1, "UI was woken");
        assert_eq!(s.matching_items(), 1, "stale unfiltered page was discarded");
        // A late delivery for an old generation is ignored.
        s.query_inbox.lock().unwrap().push(QueryDelivery::Snapshot {
            generation: 0,
            result: Err("stale".into()),
        });
        assert!(!s.drain_live_query());
        assert!(s.status_toast.as_deref() != Some("Library query failed: stale"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn suzaku_defaults() {
        let s = DesktopState::default();
        assert_eq!(s.library_name, "Suzaku");
        assert_eq!(s.layout_mode, LayoutMode::Justified);
        assert!(s.include_subfolders && s.show_captions);
        assert!(s.active_color_filter.is_none() && s.duplicate_groups.is_empty());
        assert!(!s.pairing_modal_open && s.pairing_uri.is_none() && !s.pairing_lan_enabled);
        assert!(s.progress_banner.is_none() && s.folder_context_target.is_none());
        assert!(!s.can_navigate_back() && !s.can_navigate_forward());
    }

    #[test]
    fn open_folder_generic_never_forces_a_sets_grid_at_any_depth() {
        let (mut s, dir) = live_state("open-generic");
        // Depth 1 (parent with only subfolders), depth 6 (mixed), depth 7 (leaf).
        for (fid, expect_items, expect_kids) in [(2u32, 6u32, 3usize), (6, 3, 1), (7, 1, 0)] {
            s.open_folder_generic(FolderId(fid));
            assert_eq!(s.active_view, ActiveView::SetDetail, "folder {fid}");
            assert_eq!(s.active_folder, Some(FolderId(fid)));
            assert_eq!(s.matching_items(), expect_items, "folder {fid} items");
            assert_eq!(s.store.len() as u32, expect_items);
            assert_eq!(
                s.active_subfolders.len(),
                expect_kids,
                "folder {fid} subfolders"
            );
            assert!(s.sidebar_expanded.contains(&FolderId(fid)));
        }
        // Direct-only mode shows just the folder's own items.
        s.include_subfolders = false;
        s.open_folder_generic(FolderId(2));
        assert_eq!(s.matching_items(), 0);
        s.open_folder_generic(FolderId(6));
        assert_eq!(s.matching_items(), 2);
        // Subfolder order follows sort order, then name.
        s.include_subfolders = true;
        s.open_folder_generic(FolderId(2));
        assert_eq!(
            s.active_subfolders,
            vec![FolderId(3), FolderId(8), FolderId(9)]
        );
        // Query reset: the scroll is back at the top.
        assert_eq!((s.viewport.first_row, s.viewport.sub_row_offset), (0, 0.0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn open_folder_generic_clears_smart_views() {
        let (mut s, dir) = live_state("open-clears");
        s.trash_view = true;
        s.untagged_only = true;
        s.unsorted_only = true;
        s.tags_browser_open = true;
        s.active_smart_folder = Some("top-rated".into());
        s.open_folder_generic(FolderId(1));
        assert!(!s.trash_view && !s.untagged_only && !s.unsorted_only && !s.tags_browser_open);
        assert!(s.active_smart_folder.is_none());
        assert_eq!(s.matching_items(), 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nav_history_goes_back_and_forward() {
        let (mut s, dir) = live_state("nav");
        assert!(!s.can_navigate_back());
        s.open_folder_generic(FolderId(2));
        s.open_folder_generic(FolderId(6));
        assert!(s.can_navigate_back() && !s.can_navigate_forward());
        assert_eq!(s.nav_back.len(), 2);

        s.navigate_back();
        assert_eq!(s.active_folder, Some(FolderId(2)));
        assert_eq!(s.active_view, ActiveView::SetDetail);
        assert_eq!(s.matching_items(), 6, "back re-runs the folder query");
        assert!(s.can_navigate_forward());

        s.navigate_back();
        assert_eq!(s.active_view, ActiveView::SetsGrid, "initial location");
        assert_eq!(s.active_folder, None);
        assert!(!s.can_navigate_back());
        s.navigate_back(); // no-op at the start
        assert_eq!(s.active_view, ActiveView::SetsGrid);

        s.navigate_forward();
        s.navigate_forward();
        assert_eq!(s.active_folder, Some(FolderId(6)));
        assert!(!s.can_navigate_forward());
        s.navigate_forward(); // no-op at the end
        assert_eq!(s.active_folder, Some(FolderId(6)));

        // A fresh navigation drops the forward stack.
        s.navigate_back();
        s.open_folder_generic(FolderId(7));
        assert!(!s.can_navigate_forward());
        assert_eq!(s.active_folder, Some(FolderId(7)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nav_history_is_bounded_and_skips_repeats() {
        let mut s = DesktopState::default();
        s.push_nav_history();
        s.push_nav_history();
        assert_eq!(
            s.nav_back.len(),
            1,
            "identical consecutive locations collapse"
        );
        for i in 0..250u32 {
            s.active_folder = Some(FolderId(i));
            s.push_nav_history();
        }
        assert_eq!(s.nav_back.len(), 100);
        assert_eq!(
            s.nav_back.last().unwrap().active_folder,
            Some(FolderId(249))
        );
    }

    #[test]
    fn nav_history_restores_search_and_flags() {
        let mut s = DesktopState {
            search_query: "cat".into(),
            trash_view: true,
            include_subfolders: false,
            ..DesktopState::default()
        };
        s.push_nav_history();
        s.search_query.clear();
        s.trash_view = false;
        s.include_subfolders = true;
        s.navigate_back();
        assert_eq!(s.search_query, "cat");
        assert!(s.trash_view && !s.include_subfolders);
        s.navigate_forward();
        assert!(s.search_query.is_empty() && !s.trash_view && s.include_subfolders);
    }

    #[test]
    fn duplicates_view_scans_and_is_navigable() {
        let (mut s, dir) = live_state("dupes-view");
        s.open_duplicates_view();
        assert_eq!(s.active_view, ActiveView::Duplicates);
        assert_eq!(s.duplicate_groups.len(), 2);
        assert!(s.active_subfolders.is_empty());
        s.open_folder_generic(FolderId(1));
        s.navigate_back();
        assert_eq!(s.active_view, ActiveView::Duplicates);
        assert_eq!(s.duplicate_groups.len(), 2, "back to Duplicates rescans");
        // Demo mode (no library): empty, no panic.
        let mut demo = DesktopState::default();
        demo.open_duplicates_view();
        assert!(demo.duplicate_groups.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn color_filter_flows_through_refresh_and_clears() {
        let (mut s, dir) = live_state("color-flow");
        s.active_view = ActiveView::AllItems;
        s.refresh_live_query();
        assert_eq!(s.matching_items(), 7);
        s.active_color_filter = Some(ColorFilterBucket::Red);
        s.refresh_live_query();
        assert_eq!(s.matching_items(), 0, "no palettes seeded, nothing is red");
        s.clear_all_filters();
        assert!(s.active_color_filter.is_none());
        assert_eq!(s.matching_items(), 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every Smart Folder shows how many items opening it lists: computed from the warm catalog
    /// off the UI thread, equal to what the folder really shows, and refreshed when the catalog
    /// changes.
    #[test]
    fn smart_folder_counts_match_what_each_folder_lists_and_follow_catalog_changes() {
        let (mut s, dir) = live_state("smart-counts");
        let lib = s.live_library.clone().unwrap();
        // Cold catalog: no count yet (never a SQL scan on the UI's query connection).
        s.poll_smart_folder_counts();
        assert!(
            s.smart_folder_counts.is_empty(),
            "nothing before the catalog is warm"
        );
        crate::library::tests::install_catalog(&lib);
        s.smart_counts_started = None;
        s.poll_smart_folder_counts();
        assert_eq!(s.smart_folder_counts.len(), s.smart_folders.len());
        let ids: Vec<String> = s.smart_folders.iter().map(|p| p.id.clone()).collect();
        for id in &ids {
            s.apply_smart_folder(id);
            let shown = lib
                .query_snapshot_arc(&s.live_query().expect("query"), None)
                .expect("snapshot")
                .ids
                .len() as u32;
            assert_eq!(s.smart_folder_counts[id], shown, "count of {id}");
        }
        // A rating edit changes the catalog (and its stamp): the Top Rated count follows.
        let top = s
            .smart_folders
            .iter()
            .find(|p| p.min_rating == Some(4))
            .expect("top rated")
            .id
            .clone();
        let before = s.smart_folder_counts[&top];
        s.apply_items_rating(&[ItemId(6)], 5);
        s.smart_counts_started = None;
        s.poll_smart_folder_counts();
        assert_eq!(s.smart_folder_counts[&top], before + 1);
        // Nothing changed: no new request.
        let key = s.smart_counts_key;
        s.smart_counts_started = None;
        s.poll_smart_folder_counts();
        assert_eq!(s.smart_counts_key, key);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A rebuild that lands stale during another process's burst of commits must not blank the
    /// counts: they keep their last values until the catalog is current again.
    #[test]
    fn smart_folder_counts_survive_a_stale_catalog() {
        let (mut s, dir) = live_state("smart-counts-stale");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        s.smart_counts_started = None;
        s.poll_smart_folder_counts();
        let shown = s.smart_folder_counts.clone();
        assert!(!shown.is_empty());
        // The daemon commits: the catalog is stale (held), and the next poll's key differs.
        let other = rusqlite::Connection::open(&lib.db_path).expect("second connection");
        other
            .execute("UPDATE items SET name = 'by-daemon' WHERE id = 1", [])
            .expect("foreign commit");
        s.smart_counts_key = None;
        s.smart_counts_started = None;
        s.poll_smart_folder_counts();
        assert_eq!(
            s.smart_folder_counts, shown,
            "the counts stay while the catalog is stale"
        );
        assert_eq!(s.smart_counts_key, None, "and the poll will ask again");
        // The poll counts as a query: the stale catalog is held (and the one-shot re-check
        // armed), so an idle desktop rebuilds once the other process goes quiet.
        assert!(!lib.is_catalog_ready(), "the poll holds the stale catalog");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A catalog change inside the one-second throttle used to wait for some unrelated poll
    /// (a quiet window never polls again): the poll now says when to come back.
    #[test]
    fn a_smart_folder_count_change_inside_the_throttle_schedules_a_wake() {
        let (mut s, dir) = live_state("smart-counts-wake");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        assert!(s.smart_counts_started.is_none(), "no compute has run yet");
        assert_eq!(s.poll_smart_folder_counts(), None, "computed at once");
        assert!(
            s.smart_counts_started.is_some(),
            "the compute itself opens the throttle window (the pin below only moves it)"
        );
        let top = s
            .smart_folders
            .iter()
            .find(|p| p.min_rating == Some(4))
            .expect("top rated")
            .id
            .clone();
        let before = s.smart_folder_counts[&top];
        s.apply_items_rating(&[ItemId(6)], 5);
        // Inside the throttle (pinned, so a slow machine cannot drift past it).
        s.smart_counts_started = Some(std::time::Instant::now());
        let wait = s
            .poll_smart_folder_counts()
            .expect("throttled: a wake is due");
        assert!(wait > std::time::Duration::ZERO && wait <= std::time::Duration::from_secs(1));
        assert_eq!(
            s.smart_folder_counts[&top], before,
            "not recomputed inside the throttle"
        );
        // The wake arrives after the interval: the counts follow.
        s.smart_counts_started =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1_100));
        assert_eq!(s.poll_smart_folder_counts(), None);
        assert_eq!(s.smart_folder_counts[&top], before + 1);
        // Nothing left to do: no wake either.
        assert_eq!(s.poll_smart_folder_counts(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_shared_defaults_are_the_built_in_presets() {
        let d = default_smart_folders();
        let ids: Vec<&str> = d.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["top-rated", "unseen-videos", "portrait-shots"]);
        assert_eq!(d[0].min_rating, Some(4));
        assert!(d[1].unseen_only && d[1].kinds == vec![MediaKind::Video]);
        assert_eq!(d[2].kinds, vec![MediaKind::Image]);
        assert_eq!(d[2].orientation, Some(OrientationFilter::Portrait));
    }

    /// The Eagle translator writes the persisted JSON of `SmartFolderPreset` without the type
    /// (it lives in phoenix-eagle). `from_json` ignores unknown keys, so a misspelt field would
    /// silently match everything: check every predicate it emits lands where it should.
    #[test]
    fn translated_eagle_presets_parse_into_every_predicate() {
        use crate::filters::TimePreset;
        use serde_json::json;
        let rules = json!([
            {"match": "AND", "rules": [
                {"property": "width", "method": ">=", "value": [100]},
                {"property": "height", "method": "<", "value": [50]},
                {"property": "fileSize", "method": "between", "value": [1, 2], "unit": "kb"},
                {"property": "duration", "method": ">", "value": [2], "unit": "s"},
                {"property": "btime", "method": "within", "value": [7]},
                {"property": "mtime", "method": "within", "value": [365]},
                {"property": "folders", "method": "union", "value": ["FA"]},
                {"property": "url", "method": "contain", "value": "pixiv"},
                {"property": "annotation", "method": "empty"},
                {"property": "tags", "method": "union", "value": ["a", "b"]},
                {"property": "rating", "method": "equal", "value": "none"}
            ]},
            {"match": "OR", "boolean": "FALSE", "rules": [
                {"property": "tags", "method": "union", "value": ["x"]}
            ]},
            {"match": "OR", "rules": [
                {"property": "type", "method": "equal", "value": "png"},
                {"property": "type", "method": "equal", "value": "webp"}
            ]}
        ]);
        let folders = HashMap::from([("FA".to_string(), 12u32)]);
        let raw = vec![
            json!({"id": "E1", "name": "Everything", "conditions": rules}),
            json!({"id": "E2", "name": "Kinds", "conditions": [
                {"rules": [{"property": "type", "method": "equal", "value": "video"}]},
                {"rules": [{"property": "tags", "method": "empty"}]},
                {"rules": [{"property": "folders", "method": "empty"}]},
                {"rules": [{"property": "url", "method": "not-empty"}]},
                {"rules": [{"property": "annotation", "method": "contain", "value": "wip"}]}
            ]}),
        ];
        let out = phoenix_eagle::smart_folders::translate_smart_folders(&raw, &folders);
        assert!(out.iter().all(|t| t.issues.is_empty()), "{out:?}");
        let p = SmartFolderPreset::from_json(out[0].preset.as_ref().unwrap()).unwrap();
        assert_eq!((p.id.as_str(), p.name.as_str()), ("eagle-E1", "Everything"));
        assert_eq!(p.extra.width.min, Some(100));
        assert_eq!(p.extra.height.max, Some(49));
        assert_eq!(
            (p.extra.size_bytes.min, p.extra.size_bytes.max),
            (Some(1024), Some(2048))
        );
        assert_eq!(p.extra.duration_ms.min, Some(2001));
        assert_eq!(p.extra.added.map(|t| t.preset), Some(TimePreset::Last7Days));
        assert_eq!(
            p.extra.modified.map(|t| t.preset),
            Some(TimePreset::LastYear)
        );
        assert_eq!(p.extra.folders, vec![FolderId(12)]);
        assert_eq!(p.extra.url_text, "pixiv");
        assert_eq!(p.extra.has_note, Some(false));
        assert_eq!(p.extra.rating_set, 1);
        assert_eq!(p.tags, ["a", "b"]);
        assert!(p.tags_any);
        assert_eq!(p.excluded_tags, ["x"]);
        assert_eq!(p.extensions, ["png", "webp"]);
        assert!(p.extra.has_predicates());
        // What the desktop saves back is what the translator wrote.
        assert_eq!(
            SmartFolderPreset::from_json(&p.to_json())
                .unwrap()
                .to_json(),
            p.to_json()
        );

        let k = SmartFolderPreset::from_json(out[1].preset.as_ref().unwrap()).unwrap();
        assert_eq!(k.kinds, vec![MediaKind::Video]);
        assert!(k.untagged_only && k.unsorted_only);
        assert_eq!(k.extra.has_url, Some(true));
        assert_eq!(k.extra.note_text, "wip");
    }

    /// An Eagle import that lands between the UI's load and its next save survives it, and a
    /// preset the user deletes afterwards stays deleted.
    #[test]
    fn saving_keeps_presets_an_eagle_sync_stored_meanwhile() {
        use serde_json::json;
        let (mut s, dir) = live_state("smart-merge");
        let lib = s.live_library.clone().unwrap();
        s.load_smart_folders_from_library();
        assert_eq!(s.smart_folders.len(), 3, "the built-ins");
        // The sync imports on its worker thread; the UI has not reloaded yet.
        let root = phoenix_eagle::root_meta::EagleLibraryMetadata {
            smart_folders: vec![json!({"id": "E1", "name": "Fives", "conditions": [
                {"rules": [{"property": "rating", "method": "equal", "value": 5}]}
            ]})],
            ..Default::default()
        };
        {
            let db = phoenix_db::PhoenixDb::open(lib.db_path_for_test()).unwrap();
            let r = phoenix_eagle::smart_folders::import_smart_folders(db.conn(), &root).unwrap();
            assert_eq!(r.added, 1);
        }
        s.save_current_filter_as_smart_folder("Mine");
        let ids = |list: &[SmartFolderPreset]| -> Vec<String> {
            list.iter().map(|p| p.id.clone()).collect()
        };
        let stored = lib.load_smart_folders().unwrap();
        assert!(
            ids(&stored).contains(&"eagle-E1".to_string()),
            "{:?}",
            ids(&stored)
        );
        assert!(ids(&stored).iter().any(|id| id.starts_with("smart-")));
        assert_eq!(
            ids(&s.smart_folders),
            ids(&stored),
            "the UI shows what was saved"
        );

        // What a finished desktop adoption announces.
        assert_eq!(
            s.smart_folder_import_summary().as_deref(),
            Some("Imported 1 Eagle Smart Folder")
        );

        // Deleting the imported preset now sticks, and a re-import does not revive it.
        s.smart_folders.retain(|p| p.id != "eagle-E1");
        assert!(s.save_smart_folders_to_library());
        assert!(!ids(&lib.load_smart_folders().unwrap()).contains(&"eagle-E1".to_string()));
        {
            let db = phoenix_db::PhoenixDb::open(lib.db_path_for_test()).unwrap();
            let r = phoenix_eagle::smart_folders::import_smart_folders(db.conn(), &root).unwrap();
            assert_eq!((r.added, r.updated), (0, 0));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The daemon's API updates one preset and deletes another while the desktop has the list
    /// open: the desktop's next save keeps both changes and its own edit of a third.
    #[test]
    fn saving_keeps_presets_the_api_updated_or_deleted_meanwhile() {
        let (mut s, dir) = live_state("smart-api");
        let lib = s.live_library.clone().unwrap();
        s.load_smart_folders_from_library();
        let ids: Vec<String> = s.smart_folders.iter().map(|p| p.id.clone()).collect();
        assert_eq!(ids.len(), 3, "the built-ins");
        {
            // What `POST /api/smartFolder/update` and `/delete` write.
            let db = phoenix_db::PhoenixDb::open(lib.db_path_for_test()).unwrap();
            let mut list = phoenix_eagle::smart_folders::read_presets(db.conn()).unwrap();
            list[0]["name"] = serde_json::json!("Renamed by the API");
            list.retain(|p| p["id"] != serde_json::json!(ids[1]));
            phoenix_eagle::smart_folders::write_presets(db.conn(), &list).unwrap();
        }
        // Meanwhile the desktop renames the third preset and saves.
        s.smart_folders[2].name = "Renamed here".to_string();
        assert!(s.save_smart_folders_to_library());
        let stored = lib.load_smart_folders().unwrap();
        let names: Vec<(String, String)> = stored
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        assert_eq!(
            names,
            vec![
                (ids[0].clone(), "Renamed by the API".to_string()),
                (ids[2].clone(), "Renamed here".to_string()),
            ]
        );
        assert_eq!(s.smart_folders.len(), 2, "the UI shows what was saved");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An imported preset filters the library the way its rules say (folder + format), and
    /// its relative date window is resolved when it is applied.
    #[test]
    fn an_imported_eagle_preset_lists_what_its_rules_say() {
        use crate::filters::now_ms;
        use serde_json::json;
        let (mut s, dir) = live_state("smart-eagle-apply");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        let folders = HashMap::from([("SIB2".to_string(), 9u32)]);
        let raw = vec![
            json!({"id": "A", "name": "GIFs in Sib2", "conditions": [{"rules": [
                {"property": "folders", "method": "union", "value": ["SIB2"]},
                {"property": "type", "method": "equal", "value": "gif"}
            ]}]}),
            json!({"id": "B", "name": "Small stills", "conditions": [
                {"match": "OR", "rules": [
                    {"property": "type", "method": "equal", "value": "png"},
                    {"property": "type", "method": "equal", "value": "gif"}
                ]},
                {"rules": [{"property": "width", "method": "<=", "value": [20]}]}
            ]}),
            json!({"id": "C", "name": "Recent", "conditions": [
                {"rules": [{"property": "btime", "method": "within", "value": [30]}]}
            ]}),
        ];
        let translated = phoenix_eagle::smart_folders::translate_smart_folders(&raw, &folders);
        s.smart_folders = translated
            .iter()
            .map(|t| SmartFolderPreset::from_json(t.preset.as_ref().unwrap()).unwrap())
            .collect();
        let listed = |s: &mut DesktopState, id: &str| -> Vec<u32> {
            s.apply_smart_folder(id);
            let mut ids = lib
                .query_snapshot_arc(&s.live_query().expect("query"), None)
                .expect("snapshot")
                .ids
                .clone();
            ids.sort_unstable();
            ids
        };
        assert_eq!(listed(&mut s, "eagle-A"), [7]);
        assert_eq!(listed(&mut s, "eagle-B"), [3, 4, 7]);
        // Stored with no window: applying it resolves "last 30 days" against the clock.
        s.apply_smart_folder("eagle-C");
        let added = s.live_query().unwrap().extra.added.expect("date filter");
        assert!(added.matches(now_ms()) && !added.matches(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_sync_toast_reports_untranslated_rules_even_without_new_presets() {
        let summary = EagleSyncSummary {
            smart_folder_issues: 2,
            ..EagleSyncSummary::default()
        };
        assert!(summary.changed());
        let text = format_eagle_sync_toast(&summary);
        assert!(
            text.contains("2 Eagle Smart Folder rules not carried over"),
            "{text}"
        );
        let summary = EagleSyncSummary {
            smart_folders: 1,
            ..EagleSyncSummary::default()
        };
        assert!(format_eagle_sync_toast(&summary).ends_with("· 1 Smart Folder"));
    }

    #[test]
    fn smart_folders_save_load_and_apply() {
        let (mut s, dir) = live_state("smart-flow");
        s.filter.min_rating = Some(3);
        s.filter.extensions = vec!["png".into()];
        s.orientation_filter = Some(OrientationFilter::Square);
        s.active_color_filter = Some(ColorFilterBucket::Blue);
        let before = s.smart_folders.len();
        s.save_current_filter_as_smart_folder("  My preset ");
        s.save_current_filter_as_smart_folder("   "); // ignored
        assert_eq!(s.smart_folders.len(), before + 1);
        let saved = s.smart_folders.last().unwrap().clone();
        assert_eq!(saved.name, "My preset");
        assert!(s.smart_folders.iter().filter(|p| p.id == saved.id).count() == 1);

        // A new session on the same database restores the saved list (incl. built-ins).
        let lib = s.live_library.clone().unwrap();
        let mut fresh = DesktopState {
            live_library: Some(lib),
            ..DesktopState::default()
        };
        assert_eq!(
            fresh.smart_folders.len(),
            3,
            "built-in presets before loading"
        );
        fresh.load_smart_folders_from_library();
        assert_eq!(fresh.smart_folders.len(), before + 1);
        fresh.apply_smart_folder(&saved.id);
        assert_eq!(fresh.active_view, ActiveView::AllItems);
        assert_eq!(fresh.filter.min_rating, Some(3));
        assert_eq!(fresh.filter.extensions, vec!["png".to_string()]);
        assert_eq!(fresh.orientation_filter, Some(OrientationFilter::Square));
        assert_eq!(fresh.active_color_filter, Some(ColorFilterBucket::Blue));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trash_toast_uses_the_suzaku_name() {
        let (mut s, dir) = live_state("toast");
        s.active_view = ActiveView::AllItems;
        s.refresh_live_query();
        s.apply_item_trash(ItemId(1));
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Moved to Suzaku Trash (source file untouched)")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn color_bucket_keys_round_trip() {
        for b in ColorFilterBucket::ALL {
            assert_eq!(ColorFilterBucket::from_key(b.key()), Some(b));
            assert!(!b.label().is_empty());
        }
        assert_eq!(ColorFilterBucket::from_key("nope"), None);
    }

    // ── Folder index (O(1) lookups) ─────────────────────────────────────────────────────

    fn indexed_folder(id: u32, parent: Option<u32>, sort_order: i32, name: &str) -> Folder {
        let mut f = folder(id, parent, sort_order);
        f.name = name.to_string();
        f
    }

    /// The pre-index linear implementations, kept as the reference the index must match.
    fn brute_children(folders: &[Folder], parent: Option<FolderId>) -> Vec<FolderId> {
        let mut kids: Vec<&Folder> = folders.iter().filter(|f| f.parent_id == parent).collect();
        kids.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.0.cmp(&b.id.0))
        });
        kids.into_iter().map(|f| f.id).collect()
    }

    fn brute_ring(folders: &[Folder], id: FolderId) -> Vec<FolderId> {
        let Some(parent) = folders.iter().find(|f| f.id == id).map(|f| f.parent_id) else {
            return Vec::new();
        };
        let mut ring: Vec<&Folder> = folders.iter().filter(|f| f.parent_id == parent).collect();
        ring.sort_by_key(|f| (f.sort_order, f.id.0));
        ring.into_iter().map(|f| f.id).collect()
    }

    fn big_tree(n: u32) -> Vec<Folder> {
        (0..n)
            .map(|i| {
                let parent = if i < 40 { None } else { Some(i % 40) };
                indexed_folder(
                    i,
                    parent,
                    (i % 7) as i32,
                    &format!("Set {}", (i * 37) % 101),
                )
            })
            .collect()
    }

    #[test]
    fn collection_shortcuts_follow_bracket_order_and_refresh_after_tree_edits() {
        let mut state = DesktopState {
            folders: big_tree(54_000),
            ..DesktopState::default()
        };
        let parent = FolderId(17);
        let ring = state.child_ring(Some(parent));
        assert_eq!(state.child_folder_count(parent), ring.len());
        for folder in &mut state.folders {
            folder.unseen_count =
                u32::from([ring[2], ring[303], ring[707], ring[999]].contains(&folder.id));
        }
        state.touch_folder_tree();
        assert_eq!(state.first_unseen_child(parent), Some(ring[2]));
        state.folders[ring[2].0 as usize].unseen_count = 0;
        state.touch_folder_tree();
        assert_eq!(state.first_unseen_child(parent), Some(ring[303]));
        assert_eq!(state.first_unseen_child(FolderId(18)), None);
    }

    #[test]
    fn folder_index_matches_the_linear_scans_on_a_large_tree() {
        let s = DesktopState {
            folders: big_tree(20_000),
            ..DesktopState::default()
        };
        for id in [0_u32, 39, 40, 777, 12_345, 19_999] {
            let id = FolderId(id);
            assert_eq!(s.folder(id).map(|f| f.id), Some(id), "{id:?}");
            assert_eq!(
                s.sibling_ring(id),
                brute_ring(&s.folders, id),
                "ring {id:?}"
            );
            let ring = brute_ring(&s.folders, id);
            let count = ring.len();
            let position = ring.iter().position(|&other| other == id).unwrap();
            assert_eq!(
                s.sibling_navigation(id),
                (count > 1).then(|| (
                    ring[(position + count - 1) % count],
                    ring[(position + 1) % count],
                    position,
                    count,
                )),
            );
        }
        for parent in [
            None,
            Some(FolderId(0)),
            Some(FolderId(17)),
            Some(FolderId(39)),
        ] {
            assert_eq!(
                s.child_folder_ids(parent),
                brute_children(&s.folders, parent),
                "children of {parent:?}"
            );
            let direct: Vec<FolderId> = s.child_folders(parent).iter().map(|f| f.id).collect();
            let expected: Vec<FolderId> = s
                .folders
                .iter()
                .filter(|f| f.parent_id == parent)
                .map(|f| f.id)
                .collect();
            assert_eq!(direct, expected, "child_folders keeps `folders` order");
        }
        assert!(s.folder(FolderId(999_999)).is_none());
        assert!(s.sibling_ring(FolderId(999_999)).is_empty());
    }

    #[test]
    fn folder_index_is_built_once_per_tree_revision() {
        let mut s = DesktopState {
            folders: big_tree(2_000),
            ..DesktopState::default()
        };
        let _ = s.folder(FolderId(5));
        let built_for = s.folder_index.borrow().key.clone();
        assert!(built_for.is_some(), "first lookup builds the index");
        // Many lookups later the index is the same build, not a rebuild per call.
        for i in 0..2_000 {
            let _ = s.folder(FolderId(i));
            let _ = s.child_folder_ids(Some(FolderId(i % 40)));
        }
        assert!(
            s.folder_index.borrow().key == built_for,
            "no rebuild without a change"
        );
        s.touch_folder_tree();
        let _ = s.folder(FolderId(5));
        assert!(
            s.folder_index.borrow().key != built_for,
            "touch_folder_tree invalidates the index"
        );
    }

    #[test]
    fn folder_index_follows_edits_after_touch_folder_tree() {
        let mut s = DesktopState {
            folders: vec![
                indexed_folder(1, None, 0, "Beta"),
                indexed_folder(2, None, 0, "Alpha"),
                indexed_folder(3, Some(1), 0, "Child"),
            ],
            ..DesktopState::default()
        };
        assert_eq!(
            s.child_folder_ids(None),
            [FolderId(2), FolderId(1)],
            "by name"
        );
        // An in-place rename, announced like the sidebar and inspector do.
        s.folders[1].name = "Zulu".to_string();
        s.touch_folder_tree();
        assert_eq!(s.child_folder_ids(None), [FolderId(1), FolderId(2)]);
        // A new folder (vector length changes) is seen even without a touch.
        s.folders.push(indexed_folder(4, Some(1), 0, "Another"));
        assert_eq!(
            s.child_folder_ids(Some(FolderId(1))),
            [FolderId(4), FolderId(3)]
        );
        assert_eq!(s.folder(FolderId(4)).map(|f| f.id), Some(FolderId(4)));
        assert_eq!(s.sibling_ring(FolderId(4)), [FolderId(3), FolderId(4)]);
        // A swapped-in vector of the same size and ends is still caught by `touch_folder_tree`.
        s.folders = vec![
            indexed_folder(1, None, 0, "Beta"),
            indexed_folder(9, Some(1), 0, "Nine"),
            indexed_folder(4, Some(1), 0, "Another"),
            indexed_folder(2, None, 0, "Zulu"),
        ];
        s.touch_folder_tree();
        assert!(s.folder(FolderId(3)).is_none());
        assert_eq!(s.folder(FolderId(9)).map(|f| f.id), Some(FolderId(9)));
    }

    #[test]
    fn folder_lookup_never_returns_a_stale_slot() {
        let mut s = DesktopState {
            folders: vec![
                indexed_folder(1, None, 0, "One"),
                indexed_folder(2, None, 0, "Two"),
                indexed_folder(3, None, 0, "Three"),
            ],
            ..DesktopState::default()
        };
        assert_eq!(s.folder(FolderId(3)).map(|f| f.id), Some(FolderId(3)));
        // Reordered in place with the same ends and length, and no touch: the cached slot for
        // id 2 now holds another folder; the lookup must still answer correctly.
        s.folders.swap(1, 1);
        s.folders[1] = indexed_folder(7, None, 0, "Seven");
        assert!(s.folder(FolderId(2)).is_none());
        assert_eq!(s.folder(FolderId(7)).map(|f| f.id), Some(FolderId(7)));
    }

    // ── Decode epoch, off-thread covers and selection detail ────────────────────────────

    #[test]
    fn poll_reports_newly_decoded_thumbnails_once() {
        let mut s = DesktopState::default();
        assert!(s.poll_decode_epoch() || s.last_decode_epoch == assets::decode_epoch());
        assert!(!s.poll_decode_epoch(), "nothing new since the last poll");
        let dir = std::env::temp_dir().join(format!("suzaku-epoch-poll-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("p.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .expect("png");
        assert!(assets::load_tile(&path).is_some());
        assert!(s.poll_decode_epoch(), "a decode landed: repaint");
        assert!(!s.poll_decode_epoch(), "coalesced: one repaint per batch");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn drain_until(s: &mut DesktopState, mut done: impl FnMut(&DesktopState) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done(s) && std::time::Instant::now() < deadline {
            s.drain_aux();
            s.drain_live_query();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(done(s), "background work finished in time");
    }

    #[test]
    fn folder_covers_resolve_off_the_ui_thread() {
        use std::sync::atomic::AtomicUsize;
        let (mut s, dir) = live_state("async-covers");
        // Folder 2 has items with thumbnails on disk (see `seeded_library`).
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        s.waker = Some(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        let ids = [FolderId(2), FolderId(8)];
        s.refresh_visible_folder_covers(&ids);
        assert!(
            ids.iter().all(|id| s.covers_pending.contains(id)),
            "queued, not resolved on the calling thread"
        );
        assert!(
            s.folder_meta
                .get(&FolderId(2))
                .and_then(|m| m.cover_path.as_ref())
                .is_none(),
            "nothing applied synchronously"
        );
        // A second request while the first is in flight does not queue the same folders again.
        s.refresh_visible_folder_covers(&ids);
        drain_until(&mut s, |s| s.covers_pending.is_empty());
        assert!(wakes.load(Ordering::SeqCst) >= 1, "the UI was woken");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn selection_detail_arrives_off_thread_and_stale_answers_are_dropped() {
        let (mut s, dir) = live_state("async-detail");
        s.waker = Some(Arc::new(|| {}));
        s.active_view = ActiveView::AllItems;
        s.refresh_live_query();
        drain_until(&mut s, |s| !s.loading_query && !s.store.is_empty());
        let (first, second) = (s.store.get(0).unwrap().id, s.store.get(1).unwrap().id);

        s.selected_item = Some(first);
        s.selected_item_detail = None;
        s.sync_selected_detail();
        assert_eq!(
            s.selected_item_detail.as_ref().map(|d| d.id),
            Some(first),
            "the Info panel shows the grid's summary immediately"
        );
        // Select another item before the first answer is applied.
        s.selected_item = Some(second);
        s.sync_selected_detail();
        drain_until(&mut s, |s| s.inspector_extra.is_some());
        let detail = s.selected_item_detail.as_ref().expect("detail");
        assert_eq!(detail.id, second, "only the newest request is applied");

        // A late answer for an old request or another item is ignored.
        s.aux_inbox.lock().unwrap().push(AuxDelivery::Detail {
            generation: 0,
            id: second,
            result: Box::new(Err("stale".into())),
        });
        assert!(!s.drain_aux());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_a_folder_does_not_wait_for_the_database() {
        let (mut s, dir) = live_state("async-open");
        s.waker = Some(Arc::new(|| {}));
        // Hold the DB mutex like a long-running query would: the UI call must still return.
        let lib = s.live_library.clone().expect("live");
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            lib.with_query_conn_locked_for_test(|| {
                held_tx.send(()).unwrap();
                rx.recv().unwrap();
            });
        });
        held_rx.recv().unwrap();
        let started = std::time::Instant::now();
        s.open_folder_generic(FolderId(2));
        let first = s.store.resident().next().map_or(ItemId(1), |i| i.id);
        s.select_single(first);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "open_folder_generic + select returned while the DB was busy"
        );
        tx.send(()).unwrap();
        holder.join().unwrap();
        drain_until(&mut s, |s| !s.loading_query && s.covers_pending.is_empty());
        assert!(!s.store.is_empty(), "the query still lands afterwards");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_query_interrupts_the_running_one() {
        let (mut s, dir) = live_state("interrupt");
        s.waker = Some(Arc::new(|| {}));
        s.active_view = ActiveView::AllItems;
        s.refresh_live_query();
        s.search_query = "item1".to_string();
        s.refresh_live_query();
        drain_until(&mut s, |s| !s.loading_query);
        assert_eq!(
            s.matching_items(),
            1,
            "only the newest query's page was applied"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(test)]
    mod store_tests {
        use super::*;
        use crate::grid_layout::ScrollGeom;
        use crate::item_store::QuerySnapshot;
        use phoenix_core::{ContentRating, MediaKind};

        fn summary(id: u32) -> ItemSummary {
            ItemSummary {
                id: ItemId(id),
                name: format!("item {id}"),
                ext: "png".into(),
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

        fn live_state(tag: &str) -> (DesktopState, PathBuf) {
            let (lib, dir) = crate::library::tests::seeded_library(tag);
            let boot = lib.bootstrap().expect("bootstrap");
            let state = DesktopState {
                live_library: Some(Arc::new(lib)),
                folders: boot.folders,
                folder_meta: boot.folder_meta,
                total_items: boot.total_items,
                active_view: ActiveView::AllItems,
                ..DesktopState::default()
            };
            (state, dir)
        }

        /// A state whose list is a bare 5,000-id snapshot: no row is hydrated.
        fn snapshot_only_state() -> DesktopState {
            let mut s = DesktopState::default();
            s.store.install_snapshot(
                Arc::new(QuerySnapshot::new(
                    (1..=5_000).collect(),
                    vec![(10, 10); 5_000],
                )),
                true,
                0,
            );
            s
        }

        #[test]
        fn select_all_and_shift_range_work_over_the_snapshot_without_hydrated_rows() {
            let mut s = snapshot_only_state();
            assert_eq!(s.store.resident_chunks(), 0, "nothing is hydrated");
            s.select_all_items();
            assert_eq!(s.multi_selection.len(), 5_000);
            assert_eq!(s.selected_item, Some(ItemId(1)));

            s.select_single(ItemId(4_000));
            s.select_range(ItemId(4_000), ItemId(4_010));
            assert_eq!(s.multi_selection.len(), 11);
            assert!(s.multi_selection.contains(&ItemId(4_005)));
            assert_eq!(s.selected_item, Some(ItemId(4_010)));
            // Reverse direction, endpoints across the list, and an unknown endpoint.
            s.select_range(ItemId(300), ItemId(100));
            assert_eq!(s.multi_selection.len(), 201);
            s.select_range(ItemId(100), ItemId(999_999));
            assert_eq!(
                s.multi_selection,
                HashSet::from([ItemId(100)]),
                "an unknown endpoint degrades to the known one"
            );
            assert_eq!(s.store.resident_chunks(), 0, "still nothing hydrated");
        }

        #[test]
        fn refreshing_a_cold_query_preserves_previews_beyond_the_first_screen() {
            let (mut s, dir) = live_state("cold-previews");
            let lib = s.live_library.clone().unwrap();
            crate::library::tests::seed_many_items(&lib, 256);
            let query = s.live_query().unwrap();
            let page = lib
                .query_first_page(&query, FIRST_PAINT_ITEMS, None)
                .unwrap();
            s.finish_first_page(Ok(page), false);
            let id = s.store.id_at(100).unwrap();
            let other = ItemId(900_000);
            for key in [id, other] {
                s.item_media_paths.insert(key, ("cached.png".into(), 0));
            }
            let ids = s.store.snapshot().ids.clone();
            let cold = Arc::new(QuerySnapshot::new(ids.clone(), vec![(10, 10); ids.len()]));
            let update = s.store.install_refreshed_snapshot(cold.clone(), true, 0);
            s.apply_store_update(update);
            s.retain_query_media_paths();
            assert!(s.item_media_paths.contains_key(&id));
            assert!(!s.item_media_paths.contains_key(&other));
            assert!(!cold.has_lookup(), "no full-library sort on the UI thread");
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn the_first_page_then_the_full_snapshot_install_in_two_stages() {
            let (mut s, dir) = live_state("two-stage");
            let lib = s.live_library.clone().unwrap();
            crate::library::tests::seed_many_items(&lib, 1_500);
            let query = s.live_query().expect("query");
            s.last_query = Some(query.clone());

            // Stage 1: 512 rows, fully hydrated, shown at once but flagged partial.
            let page = lib
                .query_first_page(&query, FIRST_PAINT_ITEMS, None)
                .unwrap();
            assert_eq!(page.items.len(), FIRST_PAINT_ITEMS);
            s.finish_first_page(Ok(page), false);
            assert_eq!(s.store.len(), FIRST_PAINT_ITEMS);
            assert!(s.matching_is_partial());
            assert!(s.store.get(0).is_some() && s.store.get(511).is_some());
            let first_ids: Vec<u32> = s.store.ids_in(0, 511).map(|id| id.0).collect();

            // Stage 2: the snapshot completes the list; the matching first-paint chunks survive.
            let snapshot = lib.query_snapshot(&query, None).unwrap();
            assert_eq!(
                snapshot.len(),
                1_507,
                "no COUNT query: the count is ids.len()"
            );
            assert_eq!(snapshot.ids[..512].to_vec(), first_ids);
            s.finish_snapshot(Ok(Arc::new(snapshot)));
            assert!(!s.matching_is_partial());
            assert_eq!(s.matching_items(), 1_507);
            assert_eq!(
                s.store.resident_chunks(),
                FIRST_PAINT_ITEMS / crate::item_store::CHUNK_ITEMS,
                "the first-paint chunks were kept"
            );
            assert!(s.store.get(100).is_some());
            assert!(s.store.get(1_000).is_none(), "later rows hydrate on demand");
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn async_refresh_delivers_both_stages_and_hydrates_chunks_on_demand() {
            let (mut s, dir) = live_state("async-two-stage");
            crate::library::tests::seed_many_items(s.live_library.as_ref().unwrap(), 1_500);
            s.waker = Some(Arc::new(|| {}));
            s.refresh_live_query();
            assert!(s.loading_query);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while s.loading_query && std::time::Instant::now() < deadline {
                s.drain_live_query();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(!s.loading_query);
            assert_eq!(s.matching_items(), 1_507);
            assert!(s.store.get(0).is_some(), "first-paint rows are resident");

            s.store.request_range(1_000, 1_100, 1_000);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while s.store.get(1_000).is_none() && std::time::Instant::now() < deadline {
                s.drain_hydration();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(
                s.store.get(1_000).is_some(),
                "the worker hydrated the requested chunk"
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn startup_query_paints_first_page_and_waits_for_fast_catalog_without_sql_snapshot_scan() {
            let (mut s, dir) = live_state("warmup-no-sql-scan");
            let lib = s.live_library.clone().unwrap();
            crate::library::tests::seed_many_items(&lib, 1_000);
            lib.drop_catalog();
            // Simulate an in-flight startup `FastCatalog::build_from_conn`.
            lib.set_catalog_building_for_test(true);

            s.waker = Some(Arc::new(|| {}));
            s.refresh_live_query();
            assert!(s.loading_query);

            // Stage 1: first-paint page must arrive immediately while the catalog is still building.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while s.store.is_empty() && std::time::Instant::now() < deadline {
                s.drain_live_query();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(s.store.len(), LIVE_FIRST_PAINT_ITEMS);
            assert!(s.matching_is_partial());
            assert!(
                s.loading_query,
                "full snapshot still waits on the in-flight FastCatalog build"
            );
            assert_eq!(
                lib.sql_snapshot_scans(),
                0,
                "must not run a competing full SQL snapshot scan while FastCatalog is building"
            );

            // Finish building FastCatalog and release the build flag.
            let conn = rusqlite::Connection::open_with_flags(
                &lib.db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            let cat = crate::fast_catalog::FastCatalog::build_from_conn(&conn).unwrap();
            let _ = cat.prewarm_smart_views();
            lib.install_fresh_catalog_for_test(cat);
            lib.set_catalog_building_for_test(false);

            // Stage 2: full snapshot completes seamlessly from FastCatalog with zero SQL scans.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while s.loading_query && std::time::Instant::now() < deadline {
                s.drain_live_query();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(!s.loading_query);
            assert!(!s.matching_is_partial());
            assert_eq!(s.matching_items(), 1_007);
            assert_eq!(
                lib.sql_snapshot_scans(),
                0,
                "full snapshot must come from FastCatalog, not a full SQLite scan"
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn startup_query_falls_back_to_sql_snapshot_if_catalog_build_fails() {
            let (mut s, dir) = live_state("warmup-fallback");
            let lib = s.live_library.clone().unwrap();
            crate::library::tests::seed_many_items(&lib, 600);
            lib.drop_catalog();
            lib.set_catalog_building_for_test(true);

            s.waker = Some(Arc::new(|| {}));
            s.refresh_live_query();

            // Wait for the first-paint page while the build is in flight.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while s.store.is_empty() && std::time::Instant::now() < deadline {
                s.drain_live_query();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(s.store.len(), LIVE_FIRST_PAINT_ITEMS);
            assert_eq!(lib.sql_snapshot_scans(), 0);

            // Simulate a failed FastCatalog build: flag clears without installing a catalog.
            lib.set_catalog_building_for_test(false);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while s.loading_query && std::time::Instant::now() < deadline {
                s.drain_live_query();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(!s.loading_query);
            assert!(!s.matching_is_partial());
            assert_eq!(s.matching_items(), 607);
            assert_eq!(
                lib.sql_snapshot_scans(),
                1,
                "must fall back cleanly to SQL snapshot if FastCatalog did not become ready"
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn a_refresh_with_an_unchanged_query_keeps_scroll_and_selection() {
            let (mut s, dir) = live_state("keep-scroll");
            s.refresh_live_query();
            s.select_single(ItemId(4));
            s.viewport.first_row = 3;
            s.viewport.sub_row_offset = 12.5;
            s.refresh_live_query();
            assert_eq!((s.viewport.first_row, s.viewport.sub_row_offset), (3, 12.5));
            assert_eq!(s.selected_item, Some(ItemId(4)));

            // Only a changed query (here: a search) resets the scroll to the top.
            s.search_query = "item1".to_string();
            s.refresh_live_query();
            assert_eq!((s.viewport.first_row, s.viewport.sub_row_offset), (0, 0.0));
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn every_query_dimension_resets_the_scroll() {
            let (mut s, dir) = live_state("reset-dims");
            s.refresh_live_query();
            type QueryChange = (&'static str, fn(&mut DesktopState));
            let changes: [QueryChange; 6] = [
                ("sort", |s| s.sort_dir = phoenix_core::SortDir::Asc),
                ("filter", |s| s.filter.min_rating = Some(2)),
                ("flags", |s| s.untagged_only = true),
                ("subfolders", |s| s.include_subfolders = false),
                ("trash view", |s| s.trash_view = true),
                ("folder", |s| {
                    s.active_view = ActiveView::SetDetail;
                    s.active_folder = Some(FolderId(2));
                }),
            ];
            for (name, change) in changes {
                s.viewport.first_row = 5;
                change(&mut s);
                s.refresh_live_query();
                assert_eq!(s.viewport.first_row, 0, "{name} change resets the scroll");
                s.viewport.first_row = 5;
                s.refresh_live_query();
                assert_eq!(
                    s.viewport.first_row, 5,
                    "{name}: an identical refresh keeps it"
                );
            }
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn optimistic_edits_patch_the_cached_row_in_place() {
            let (mut s, dir) = live_state("patch");
            s.refresh_live_query();
            let id = s.store.get(0).unwrap().id;
            s.viewport.first_row = 2;
            s.apply_item_rating(id, 4);
            s.apply_item_favourite(id, true);
            s.apply_item_seen(id, true);
            s.apply_item_rename(id, "renamed".into());
            let row = s.store.get_by_id(id).unwrap();
            assert_eq!((row.rating, row.favourite, row.seen), (4, true, true));
            assert_eq!(row.name, "renamed");
            assert_eq!(s.viewport.first_row, 2, "an edit never moves the scroll");

            // The same edits survive a refresh (they were written to the database).
            s.refresh_live_query();
            let row = s.store.get_by_id(id).unwrap();
            assert_eq!(
                (row.rating, row.favourite, row.name.as_str()),
                (4, true, "renamed")
            );

            // Trash removes the id from the snapshot and keeps the rest.
            let before = s.store.len();
            s.apply_item_trash(id);
            assert_eq!(s.store.len(), before - 1);
            assert!(!s.store.contains(id));
            assert_eq!(s.matching_items() as usize, before - 1);
            assert!(s.selected_item.is_none_or(|sel| sel != id));
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn square_bracket_navigation_stays_inside_the_sibling_folders() {
            let (mut s, dir) = live_state("brackets");
            // Folder 3 has the siblings 8 and 9 under folder 2 (4, 1 and 2 items).
            s.open_folder_generic(FolderId(3));
            assert_eq!(
                (s.active_view, s.matching_items()),
                (ActiveView::SetDetail, 4)
            );
            let library_total = 7;
            for (expected, count) in [(8u32, 1u32), (9, 2), (3, 4), (8, 1)] {
                s.next_set();
                assert_eq!(s.active_folder, Some(FolderId(expected)));
                assert_eq!(
                    s.active_view,
                    ActiveView::SetDetail,
                    "never falls back to All items"
                );
                assert_eq!(
                    s.matching_items(),
                    count,
                    "folder {expected} lists only its own items"
                );
                assert_ne!(s.matching_items(), library_total);
                assert!(s.sidebar_expanded.contains(&FolderId(expected)));
                let bar = crate::grid::bar_model(&s).expect("bar");
                if bar.kind == crate::grid::BarKind::Siblings {
                    assert!(
                        bar.chips
                            .iter()
                            .any(|c| c.id == FolderId(expected) && c.active),
                        "a leaf folder is highlighted among its siblings"
                    );
                } else {
                    assert_eq!(
                        bar.kind,
                        crate::grid::BarKind::Children,
                        "folder {expected}"
                    );
                }
            }
            s.prev_set();
            assert_eq!(s.active_folder, Some(FolderId(3)));
            assert_eq!(s.matching_items(), 4);
            assert_eq!(s.nav_back.len(), 6, "every step is a history entry");
            let _ = std::fs::remove_dir_all(dir);
        }

        fn scrolling_state(items: u32) -> DesktopState {
            let mut s = DesktopState::default();
            s.set_window_items((0..items).map(summary).collect());
            *s.scroll_geom.borrow_mut() = Some(ScrollGeom::Uniform {
                heading_h: 0.0,
                columns: 4,
                row_h: 100.0,
                items,
                viewport_h: 500.0,
            });
            s
        }

        #[test]
        fn keyboard_navigation_keeps_the_active_item_in_view() {
            let mut s = scrolling_state(1_000);
            s.select_next_item();
            assert_eq!(s.selected_item, Some(ItemId(0)));
            assert_eq!(s.scroll_px(), 0.0);
            for _ in 0..20 {
                s.select_next_item();
            }
            // Item 20 is in row 5 (500..600): the view moved down just enough (plus a little pad).
            assert_eq!(s.selected_item, Some(ItemId(20)));
            assert_eq!(s.scroll_px(), 108.0);
            for _ in 0..16 {
                s.select_prev_item();
            }
            // Item 4 is in row 1, above the viewport top (108): the view moves up to it.
            assert_eq!(s.selected_item, Some(ItemId(4)));
            assert_eq!(s.scroll_px(), 92.0);
            // Moving within the visible rows does not scroll.
            let before = s.scroll_px();
            s.select_next_item();
            assert_eq!(s.scroll_px(), before);
        }

        #[test]
        fn home_end_and_page_keys_scroll_the_whole_list() {
            let mut s = scrolling_state(1_000);
            // 250 rows × 100 px, 500 px viewport → 24,500 px of travel.
            s.scroll_to_end();
            assert_eq!(s.scroll_px(), 24_500.0);
            assert_eq!(
                (s.viewport.first_row, s.viewport.sub_row_offset),
                (245, 0.0)
            );
            s.scroll_to_start();
            assert_eq!(s.scroll_px(), 0.0);
            s.scroll_by_pages(1);
            assert_eq!(s.scroll_px(), 450.0, "a page is 90% of the viewport");
            s.scroll_by_pages(1);
            assert_eq!(s.scroll_px(), 900.0);
            s.scroll_by_pages(-1);
            assert_eq!(s.scroll_px(), 450.0);
            s.scroll_by_pages(-5);
            assert_eq!(s.scroll_px(), 0.0, "clamped at the top");
            s.set_scroll_px(1.0e12);
            assert_eq!(s.scroll_px(), 24_500.0, "clamped at the end");
            s.set_scroll_px(f64::NAN);
            assert_eq!(s.scroll_px(), 0.0);
            // Without a drawn canvas there is nothing to scroll.
            let mut idle = DesktopState::default();
            idle.scroll_to_end();
            idle.scroll_by_pages(1);
            assert_eq!(idle.scroll_px(), 0.0);
        }

        #[test]
        fn a_bulk_trash_removes_the_ids_from_the_snapshot_in_one_pass() {
            let mut s = DesktopState::default();
            s.set_window_items((0..3_000).map(summary).collect());
            s.total_items = 3_000;
            let ids: HashSet<ItemId> = (0..1_000u32).map(|i| ItemId(i * 3)).collect();
            s.multi_selection = ids.clone();
            s.selected_item = Some(ItemId(3));
            let (epoch, edits) = (s.store.epoch(), s.store.edit_sequence());
            s.finish_items_trashed(&ids);
            assert_eq!(s.store.len(), 2_000);
            assert_ne!(
                s.store.epoch(),
                epoch,
                "a structural edit is a new snapshot"
            );
            assert_eq!(
                s.store.edit_sequence() - edits,
                1,
                "one removal pass, not one per id"
            );
            assert!(s.multi_selection.is_empty());
            assert_eq!(s.total_items, 2_000);
            assert_eq!(s.trash_count, 1_000);
            assert_eq!(
                s.selected_item,
                s.store.first_id(),
                "the selection moved on"
            );
        }
    }

    #[test]
    fn a_synchronous_refresh_fills_the_thumbnail_paths_of_the_first_chunks() {
        let (mut s, dir) = live_state("sync-media");
        let root = s
            .live_library
            .as_ref()
            .unwrap()
            .library_root
            .clone()
            .unwrap();
        let info = root.join("images").join("EAGLE00000001.info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("item1.JPG"), b"jpg").unwrap();
        s.refresh_live_query();
        assert_eq!(s.store.len(), 7);
        let (path, _) = s
            .item_media_paths
            .get(&ItemId(1))
            .expect("hydrating the first chunk resolved the thumbnail");
        assert!(path.file_name().unwrap().eq_ignore_ascii_case("item1.JPG"));
        assert_eq!(std::fs::read(path).unwrap(), b"jpg");
        assert!(
            !s.item_media_paths.contains_key(&ItemId(5)),
            "no file, no path"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn search_autocomplete_suggests_partial_tags_folders_and_operators() {
        let mut s = DesktopState::default();
        s.tag_catalog.insert(
            TagId(10),
            TagDisplayInfo {
                name: "thighhighs".to_string(),
                group: "Clothing".to_string(),
            },
        );
        s.tag_catalog.insert(
            TagId(11),
            TagDisplayInfo {
                name: "black thighhighs".to_string(),
                group: "Clothing".to_string(),
            },
        );
        let hits = s.search_autocomplete_suggestions("thigh");
        assert!(
            hits.iter().any(|h| h.label == "thighhighs"),
            "partial query `thigh` must suggest `thighhighs`, got {hits:?}"
        );
        assert_eq!(
            hits[0].label, "thighhighs",
            "prefix match `thighhighs` ranks ahead of infix `black thighhighs`"
        );
        let picked = hits[0].clone();
        s.apply_search_suggestion(&picked);
        assert!(
            s.filter
                .tags
                .contains(&phoenix_core::TagPredicate::Has(TagId(10))),
            "picking a tag suggestion adds the tag filter chip"
        );
    }

    #[test]
    fn clear_all_filters_resets_every_stale_field_and_defaults_are_expected() {
        let mut s = DesktopState::default();
        assert_eq!(s.prefs.viewer_wheel_mode, ViewerWheelMode::Zoom);
        assert!(s.subfolders_expanded);
        assert_eq!(s.prefs.viewer_preload_radius, 3);

        s.search_query = "cosplay".to_string();
        s.search_edit = TextEdit::new("cosplay");
        s.active_color_filter = Some(ColorFilterBucket::Blue);
        s.filter.oklab_bins = vec![12];
        s.filter.min_rating = Some(4);
        s.filter.favourite_only = true;
        s.orientation_filter = Some(OrientationFilter::Portrait);
        s.untagged_only = true;
        s.unsorted_only = true;

        s.clear_all_filters();
        assert!(s.search_query.is_empty());
        assert!(s.search_edit.text.is_empty());
        assert_eq!(s.active_color_filter, None);
        assert!(s.filter.oklab_bins.is_empty());
        assert_eq!(s.filter.min_rating, None);
        assert!(!s.filter.favourite_only);
        assert_eq!(s.orientation_filter, None);
        assert!(!s.untagged_only);
        assert!(!s.unsorted_only);
    }

    // ── persisted UI flags, studio split, per-folder sort, presets, paste ──────

    #[test]
    fn upgrading_with_captions_off_keeps_the_info_line_off_too() {
        let load = |json: &str| DesktopPreferences::from_json(json).expect("parses");
        // Before the Item info switch existed, hiding captions hid the whole caption.
        let hidden = load(r#"{"show_captions": false}"#);
        assert!(!hidden.show_captions && !hidden.view.show_item_info);
        let hidden_with_other_view_keys =
            load(r#"{"show_captions": false, "view": {"show_extension": true}}"#);
        assert!(!hidden_with_other_view_keys.view.show_item_info);
        assert!(
            hidden_with_other_view_keys.view.show_extension,
            "other view keys survive"
        );
        // Captions on (or never configured): info stays on, as before.
        assert!(load(r#"{"show_captions": true}"#).view.show_item_info);
        assert!(load("{}").view.show_item_info);
        // A file that already has the switch is respected: name off, info on is a real choice.
        let info_only = load(r#"{"show_captions": false, "view": {"show_item_info": true}}"#);
        assert!(!info_only.show_captions && info_only.view.show_item_info);
        // And once saved it is written out, so the migration never runs a second time.
        let json = serde_json::to_string(&hidden).expect("serializes");
        assert!(json.contains("\"show_item_info\":false"));
        assert!(
            !DesktopPreferences::from_json(&json)
                .unwrap()
                .view
                .show_item_info
        );
    }

    #[test]
    fn loading_a_settings_file_keeps_captions_off_and_survives_unknown_keys() {
        let dir = std::env::temp_dir().join(format!("suzaku-prefs-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("desktop_settings.json");
        // An older file with captions off and an entry this build doesn't know.
        std::fs::write(
            &path,
            r#"{"show_captions": false, "shortcuts": {"NoSuchAction": "Ctrl+Q"}}"#,
        )
        .expect("write");
        let prefs = DesktopPreferences::load_from(&path);
        assert!(!prefs.show_captions);
        assert!(
            !prefs.view.show_item_info,
            "the caption migration also runs on the lenient path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_date_presets_follow_the_clock_in_the_live_query_and_smart_folders() {
        use crate::filters::{TimeFilter, TimePreset, now_ms};
        let mut s = DesktopState::default();
        // A chip picked "long ago": the stored window is stale, the preset is what counts.
        s.extra.added = Some(TimeFilter {
            preset: TimePreset::Last7Days,
            from_ms: Some(0),
            to_ms: Some(86_400_000),
        });
        let t = s.live_query().expect("query").extra.added.expect("added");
        assert!(t.matches(now_ms()), "Last 7 days covers now");
        assert!(
            !t.matches(86_400_000 / 2),
            "and not the day it was stored on"
        );
        // A Smart Folder keeps the preset, so applying it later resolves it afresh.
        s.save_current_filter_as_smart_folder("Recent");
        let preset = s.smart_folders.last().cloned().expect("saved");
        assert_eq!(
            preset.extra.added.map(|t| t.preset),
            Some(TimePreset::Last7Days)
        );
        s.clear_all_filters();
        s.apply_smart_folder(&preset.id);
        assert!(
            s.live_query()
                .unwrap()
                .extra
                .added
                .unwrap()
                .matches(now_ms())
        );
        // A custom range is absolute.
        s.extra.added = TimeFilter::custom("2020-01-01", "2020-01-31");
        let custom = s.live_query().unwrap().extra.added.unwrap();
        assert!(!custom.matches(now_ms()));
        assert_eq!(Some(custom), s.extra.added);
    }

    #[test]
    fn shortcut_bindings_saved_under_the_old_zoom_names_keep_their_meaning() {
        use ShortcutAction as A;
        let parse = |name: &str| serde_json::from_str::<A>(&format!("\"{name}\"")).expect(name);
        // `GridZoomIn` meant one column fewer, `GridZoomOut` one column more.
        assert_eq!(parse("GridZoomIn"), A::GridFewerColumns);
        assert_eq!(parse("GridZoomOut"), A::GridMoreColumns);
        assert_eq!(parse("GridMoreColumns"), A::GridMoreColumns);
        // And plus is more: the default chords.
        assert_eq!(A::GridMoreColumns.default_chord(), KeyChord::ctrl("="));
        assert_eq!(A::GridFewerColumns.default_chord(), KeyChord::ctrl("-"));
    }

    #[test]
    fn old_settings_files_keep_subfolders_and_captions_on() {
        // A settings file written before these fields existed.
        let old: DesktopPreferences =
            serde_json::from_str(r#"{"dark":false,"card_radius":4.0}"#).expect("parses");
        assert!(old.include_subfolders, "missing field defaults to on");
        assert!(old.show_captions, "missing field defaults to on");
        assert!(old.right_studio_split);
        assert!(old.panel_docks.is_default());
        assert!(old.folder_sort_overrides.is_empty());
    }

    #[test]
    fn ui_flags_round_trip_through_prefs_and_load_on_startup() {
        let mut s = DesktopState::default();
        s.set_show_captions(false);
        s.set_include_subfolders(false);
        s.set_right_studio_split(true);
        assert!(!s.prefs.show_captions && !s.prefs.include_subfolders);
        assert!(s.prefs.right_studio_split);
        let json = serde_json::to_string(&s.prefs).expect("serializes");
        let loaded: DesktopPreferences = serde_json::from_str(&json).expect("parses");
        let mut fresh = DesktopState::default();
        fresh.apply_loaded_prefs(loaded);
        assert!(!fresh.show_captions);
        assert!(!fresh.include_subfolders);
        assert!(fresh.right_studio_split);
        // Writes from elsewhere (MCP, palette, keys) are picked up by the poll-time sync.
        fresh.show_captions = true;
        assert!(fresh.sync_ui_prefs());
        assert!(fresh.prefs.show_captions);
        assert!(!fresh.sync_ui_prefs(), "nothing left to save");
    }

    #[test]
    fn inspector_and_assistant_dock_independently_side_by_side() {
        let mut s = DesktopState::default();
        assert!(s.inspector_open && s.right_studio_split);
        s.toggle_assistant();
        assert!(
            s.assistant_open && s.inspector_open,
            "opening AI docks beside Info instead of replacing it"
        );
        assert!(s.inspector_docked() && s.assistant_docked());
        s.toggle_inspector();
        assert!(!s.inspector_open && s.assistant_open);
        s.toggle_inspector();
        assert!(s.inspector_open && s.assistant_open);
    }

    #[test]
    fn folder_sort_is_remembered_per_folder_and_restored_outside() {
        let mut s = DesktopState {
            folders: vec![test_folder(1), test_folder(2)],
            ..DesktopState::default()
        };
        s.open_folder_generic(FolderId(1));
        s.sort_key = SortKey::Name;
        s.sort_dir = SortDir::Asc;
        s.remember_folder_sort();
        s.refresh_live_query();
        assert_eq!(
            s.prefs.folder_sort_overrides.get(&FolderId(1)),
            Some(&SortOrder {
                key: SortKey::Name,
                dir: SortDir::Asc
            })
        );

        // Another folder without a remembered sort uses the library-wide sort.
        s.open_folder_generic(FolderId(2));
        assert_eq!(
            (s.sort_key, s.sort_dir),
            (SortKey::CreatedAt, SortDir::Desc)
        );
        // Back in folder 1: its sort returns.
        s.open_folder_generic(FolderId(1));
        assert_eq!((s.sort_key, s.sort_dir), (SortKey::Name, SortDir::Asc));
        // History navigation applies it too.
        s.open_library_root();
        assert_eq!(s.sort_key, SortKey::CreatedAt);
        s.navigate_back();
        assert_eq!(s.sort_key, SortKey::Name);

        // The override map survives a JSON round trip (FolderId map keys).
        let json = serde_json::to_string(&s.prefs).expect("serializes");
        let back: DesktopPreferences = serde_json::from_str(&json).expect("parses");
        assert_eq!(back.folder_sort_overrides, s.prefs.folder_sort_overrides);
    }

    fn test_folder(id: u32) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: None,
            name: format!("F{id}"),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: id as i32,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 3,
            eagle_extra_json: None,
        }
    }

    #[test]
    fn smart_folder_presets_keep_tags_bins_search_and_flags() {
        let mut s = DesktopState::default();
        s.tag_catalog.insert(
            TagId(5),
            TagDisplayInfo {
                name: "Kyoto".into(),
                group: "Place".into(),
            },
        );
        s.filter.tags = vec![phoenix_core::TagPredicate::Has(TagId(5))];
        s.filter.oklab_bins = vec![3, 9];
        s.search_query = "temple".into();
        s.untagged_only = false;
        s.unsorted_only = true;
        s.save_current_filter_as_smart_folder("Kyoto temples");
        let preset = s.smart_folders.last().cloned().expect("saved");
        assert_eq!(preset.tags, vec!["Kyoto".to_string()]);
        assert_eq!(preset.oklab_bins, vec![3, 9]);
        assert_eq!(preset.search_query, "temple");
        assert!(preset.unsorted_only);

        let back = SmartFolderPreset::from_json(&preset.to_json()).expect("round trip");
        assert_eq!(back.tags, preset.tags);
        assert_eq!(back.oklab_bins, preset.oklab_bins);
        assert_eq!(back.search_query, preset.search_query);
        assert!(back.unsorted_only && !back.untagged_only);
        assert!(back.summary().contains("#Kyoto"));

        // Older presets without the new keys still parse.
        let legacy = SmartFolderPreset::from_json(
            &serde_json::json!({"id": "x", "name": "Old", "min_rating": 4}),
        )
        .expect("legacy");
        assert!(legacy.tags.is_empty() && legacy.search_query.is_empty());

        // Applying resolves names back to ids (case-insensitive) and restores the search.
        s.clear_all_filters();
        s.apply_smart_folder(&preset.id);
        assert_eq!(
            s.filter.tags,
            vec![phoenix_core::TagPredicate::Has(TagId(5))]
        );
        assert_eq!(s.filter.oklab_bins, vec![3, 9]);
        assert_eq!(s.search_query, "temple");
        assert_eq!(s.search_edit.text, "temple");
        assert!(s.unsorted_only);
    }

    #[test]
    fn smart_folders_round_trip_the_whole_tag_filter() {
        use phoenix_core::TagPredicate as P;
        let mut s = DesktopState::default();
        for (id, name) in [(1, "Kyoto"), (2, "Night"), (3, "Rain"), (4, "Blurry")] {
            s.tag_catalog.insert(
                TagId(id),
                TagDisplayInfo {
                    name: name.into(),
                    group: "g".into(),
                },
            );
        }
        // Any-of two tags, one excluded tag, and the "no tags" predicate.
        s.filter.tags = vec![
            P::Untagged,
            P::AnyOf(vec![TagId(1), TagId(2)]),
            P::Not(TagId(4)),
        ];
        s.filter_ui.tag_any = true;
        s.save_current_filter_as_smart_folder("Any of two");
        let preset = s.smart_folders.last().cloned().expect("saved");
        assert_eq!(preset.tags, vec!["Kyoto".to_string(), "Night".to_string()]);
        assert_eq!(preset.excluded_tags, vec!["Blurry".to_string()]);
        assert!(preset.tags_any && preset.tag_untagged);
        let summary = preset.summary();
        assert!(summary.contains("any of #Kyoto #Night"), "{summary}");
        assert!(summary.contains("not #Blurry"), "{summary}");

        // Through JSON and back.
        let back = SmartFolderPreset::from_json(&preset.to_json()).expect("round trip");
        assert_eq!(back.tags, preset.tags);
        assert_eq!(back.excluded_tags, preset.excluded_tags);
        assert!(back.tags_any && back.tag_untagged);

        // Applying restores the exact predicates and the filter bar's Any / All mode.
        s.clear_all_filters();
        s.filter_ui.tag_any = false;
        s.apply_smart_folder(&preset.id);
        assert_eq!(
            s.filter.tags,
            vec![
                P::Untagged,
                P::AnyOf(vec![TagId(1), TagId(2)]),
                P::Not(TagId(4))
            ]
        );
        assert!(s.filter_ui.tag_any);
        let (inc, exc, any) = s.tag_filter_parts();
        assert_eq!((inc.len(), exc, any), (2, vec![TagId(4)], true));

        // All-of mode with an exclusion round-trips too, and updating from the filter keeps it.
        s.clear_all_filters();
        s.filter_ui.tag_any = false;
        s.filter.tags = vec![P::Has(TagId(1)), P::Has(TagId(3)), P::Not(TagId(2))];
        s.save_current_filter_as_smart_folder("All of two");
        let all = s.smart_folders.last().cloned().expect("saved");
        assert!(!all.tags_any && !all.tag_untagged);
        assert_eq!(all.excluded_tags, vec!["Night".to_string()]);
        s.clear_all_filters();
        s.apply_smart_folder(&all.id);
        assert_eq!(
            s.filter.tags,
            vec![P::Has(TagId(1)), P::Has(TagId(3)), P::Not(TagId(2))]
        );
        assert!(!s.filter_ui.tag_any);

        // Older presets without the new keys still parse as plain all-of.
        let legacy = SmartFolderPreset::from_json(
            &serde_json::json!({"id": "x", "name": "Old", "tags": ["Kyoto"]}),
        )
        .expect("legacy");
        assert!(legacy.excluded_tags.is_empty() && !legacy.tags_any && !legacy.tag_untagged);
    }

    #[test]
    fn smart_folder_with_a_missing_tag_says_so() {
        let mut s = DesktopState::default();
        let mut preset = SmartFolderPreset::new("p", "Gone");
        preset.tags = vec!["deleted-tag".into()];
        s.smart_folders = vec![preset];
        s.apply_smart_folder("p");
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.contains("not found: deleted-tag"))
        );
    }

    #[test]
    fn pasted_text_splits_into_urls_and_existing_paths() {
        let dir = std::env::temp_dir().join(format!("suzaku-paste-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let file = dir.join("a.png");
        std::fs::write(&file, b"x").expect("file");
        let text = format!(
            "https://example.com/a.jpg?x=1\n\"{}\"\nfile://{}\n/definitely/not/here.png\nhello\nhttp://e.org/b.png http://e.org/c.png",
            file.display(),
            file.display()
        );
        let (paths, urls) = parse_paste_targets(&text);
        assert_eq!(
            paths,
            vec![file.clone()],
            "existing paths only, deduplicated"
        );
        assert_eq!(
            urls,
            vec![
                "https://example.com/a.jpg?x=1".to_string(),
                "http://e.org/b.png".to_string(),
                "http://e.org/c.png".to_string()
            ]
        );
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            download_file_name("https://e.org/x/photo.jpg?w=2", 0),
            "photo.jpg"
        );
        assert_eq!(download_file_name("https://e.org/", 3), "pasted-3");
        assert_eq!(download_file_name("https://e.org/a b.png", 0), "a_b.png");
    }

    #[test]
    fn paste_with_nothing_importable_toasts() {
        let mut s = DesktopState::default();
        assert!(!s.paste_import(&rune::ClipboardContent::new("just some words")));
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.contains("no files, image or http(s) URLs"))
        );
        // Importable text without a library explains that too.
        assert!(!s.paste_import(&rune::ClipboardContent::new("https://e.org/a.png")));
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Open a Suzaku library"))
        );
        // So does a copied image.
        s.status_toast = None;
        let png = rune::clipboard::ClipboardImage::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap();
        assert!(!s.paste_import(&rune::ClipboardContent::default().with_image(png)));
        assert!(
            s.status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Open a Suzaku library"))
        );
    }

    #[test]
    fn closing_settings_clears_the_filter() {
        let mut s = DesktopState::default();
        s.open_settings(SettingsTab::General);
        s.settings_filter_edit = TextEdit::new("loupe");
        s.close_settings();
        assert!(s.settings_filter_edit.text.is_empty());
    }

    #[test]
    fn toggle_tag_filter_appends_and_removes_one_tag() {
        let mut s = DesktopState {
            active_view: ActiveView::SetDetail,
            active_folder: Some(FolderId(3)),
            ..DesktopState::default()
        };
        s.filter.tags = vec![phoenix_core::TagPredicate::Not(TagId(1))];
        assert!(s.toggle_tag_filter(TagId(2)));
        assert_eq!(
            s.filter.tags,
            vec![
                phoenix_core::TagPredicate::Not(TagId(1)),
                phoenix_core::TagPredicate::Has(TagId(2))
            ]
        );
        assert!(!s.toggle_tag_filter(TagId(2)));
        assert_eq!(
            s.filter.tags,
            vec![phoenix_core::TagPredicate::Not(TagId(1))]
        );
        assert_eq!(s.active_folder, Some(FolderId(3)));
        assert_eq!(s.active_view, ActiveView::SetDetail);
    }

    #[test]
    fn adopted_eagle_libraries_get_a_slugged_database_path() {
        let dir = std::path::Path::new("/data/libraries");
        let a = adopted_db_for(
            std::path::Path::new("/mnt/usb/My Cosplay!.library"),
            Some(dir),
        )
        .unwrap();
        assert!(a.ends_with("suzaku.db"));
        assert!(
            a.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("my-cosplay-")
        );
        let b = adopted_db_for(
            std::path::Path::new("/mnt/other/My Cosplay!.library"),
            Some(dir),
        )
        .unwrap();
        assert_ne!(a, b, "same-named libraries never share a folder");
        let dot = adopted_db_for(std::path::Path::new("/x/.library"), Some(dir)).unwrap();
        assert!(
            dot.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("library-")
        );
        assert_eq!(
            adopted_db_for(std::path::Path::new("/x/a.library"), None),
            None
        );
    }

    #[test]
    fn display_library_name_never_shows_phoenix() {
        assert_eq!(display_library_name("Phoenix"), "Suzaku");
        assert_eq!(display_library_name("  "), "Suzaku");
        assert_eq!(display_library_name("phoenix"), "Suzaku");
        assert_eq!(display_library_name("Cosplay"), "Cosplay");
    }

    #[test]
    fn finds_an_existing_database_by_its_library_root() {
        let (lib, dir) = crate::library::tests::seeded_library("find-root");
        let db = lib.db_path.clone();
        let root = dir.join("Seed.library");
        drop(lib);
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [root.to_string_lossy().to_string()],
            )
            .unwrap();
        }
        assert_eq!(
            find_db_with_library_root(&root, std::slice::from_ref(&db)),
            Some(db.clone())
        );
        assert_eq!(
            find_db_with_library_root(&dir.join("Other.library"), &[db]),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_mode_blocks_every_persisted_write_and_folder_notes() {
        let mut s = DesktopState::default();
        s.prefs.read_only_mode = true;
        assert!(!s.persist(|_| Ok(())));
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Read-only mode is on")
        );
        s.status_toast = None;
        s.apply_item_add_tag(ItemId(1), "kyoto");
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Read-only mode is on")
        );
        s.status_toast = None;
        s.trigger_auto_tag(&[ItemId(1)]);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Read-only mode is on")
        );
        s.prefs.read_only_mode = false;
        assert!(s.persist(|_| Ok(())));
    }

    #[test]
    fn opening_a_non_eagle_folder_explains_instead_of_adopting() {
        let mut s = DesktopState::default();
        let dir = std::env::temp_dir().join(format!("suzaku-not-eagle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        s.open_library_path(dir.clone());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Not an Eagle library")
        );
        assert!(s.library_job.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── Background & Startup, Eagle sync ────────────────────────────────────────────────

    #[test]
    fn background_and_sync_preferences_default_and_load_from_older_files() {
        let d = DesktopPreferences::default();
        assert!(!d.start_at_boot);
        assert!(!d.start_minimized);
        assert!(d.keep_running_in_background);
        assert!(d.eagle_auto_sync);
        // A settings file written before these options existed.
        let old: DesktopPreferences =
            serde_json::from_str(r#"{"dark": false, "read_only_mode": true}"#).expect("old file");
        assert!(!old.dark && old.read_only_mode);
        assert!(!old.start_at_boot);
        assert!(!old.start_minimized);
        assert!(old.keep_running_in_background);
        assert!(old.eagle_auto_sync);
        // Round trip.
        let changed = DesktopPreferences {
            start_at_boot: true,
            start_minimized: true,
            keep_running_in_background: false,
            eagle_auto_sync: false,
            ..DesktopPreferences::default()
        };
        let back: DesktopPreferences =
            serde_json::from_str(&serde_json::to_string(&changed).unwrap()).unwrap();
        assert!(back.start_at_boot && back.start_minimized);
        assert!(!back.keep_running_in_background && !back.eagle_auto_sync);
    }

    #[test]
    fn background_toggles_flip_and_register_the_login_item() {
        let mut s = DesktopState::default();
        s.toggle_start_at_boot();
        assert!(s.prefs.start_at_boot);
        assert!(
            s.login_item_job.is_some(),
            "registration runs off the UI thread"
        );
        assert!(s.drain_login_item_job());
        assert!(s.prefs.start_at_boot, "registered");
        assert!(s.login_item_status_note.is_none());
        assert!(s.login_item_job.is_none());

        // With Start at Boot on, Start Minimized re-registers (the args change).
        s.toggle_start_minimized();
        assert!(s.prefs.start_minimized);
        assert!(s.login_item_job.is_some());
        assert!(s.drain_login_item_job());
        // With it off, nothing is registered.
        s.toggle_start_at_boot();
        assert!(s.drain_login_item_job());
        s.toggle_start_minimized();
        assert!(!s.prefs.start_minimized);
        assert!(s.login_item_job.is_none());

        s.toggle_keep_running_in_background();
        assert!(!s.prefs.keep_running_in_background);
        s.toggle_eagle_auto_sync();
        assert!(!s.prefs.eagle_auto_sync);
    }

    #[test]
    fn a_ui_save_never_drops_the_daemon_autostart_command_a_worker_persisted() {
        let dir = std::env::temp_dir().join(format!("suzaku-autostart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop_settings.json");
        let ui_copy = DesktopPreferences::default(); // loaded before the worker ran
        assert!(DesktopPreferences::persist_daemon_autostart_removed_at(
            &path, "cmd-1"
        ));
        // The UI thread saves its older copy afterwards.
        assert!(ui_copy.save_to(&path));
        let (back, _) = DesktopPreferences::load_with_notes(&path);
        assert_eq!(back.daemon_autostart_removed.as_deref(), Some("cmd-1"));
        // Concurrent writers never share a temp file or lose the file.
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        assert!(DesktopPreferences::default().save_to(&path));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let (back, notes) = DesktopPreferences::load_with_notes(&path);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(back.daemon_autostart_removed.as_deref(), Some("cmd-1"));
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        // Written back: later saves stop carrying it.
        DesktopPreferences::forget_persisted_daemon_autostart(&path);
        assert!(DesktopPreferences::default().save_to(&path));
        assert_eq!(
            DesktopPreferences::load_with_notes(&path)
                .0
                .daemon_autostart_removed,
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The daemon's MCP gate fails closed without `desktop_settings.json`, so a first launch
    /// writes the defaults; an existing file (the user's choices) is never overwritten.
    #[test]
    fn a_first_launch_writes_the_settings_file_but_never_replaces_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop_settings.json");
        assert!(DesktopPreferences::default().save_to_if_missing(&path));
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["mcp_enabled"], serde_json::json!(true));
        assert_eq!(raw["mcp_write_mode"], serde_json::json!("DirectControl"));

        let chosen = DesktopPreferences {
            mcp_write_mode: McpWriteMode::ReadOnly,
            ..DesktopPreferences::default()
        };
        assert!(chosen.save_to(&path));
        assert!(!DesktopPreferences::default().save_to_if_missing(&path));
        assert_eq!(
            DesktopPreferences::load_with_notes(&path).0.mcp_write_mode,
            McpWriteMode::ReadOnly
        );
    }

    /// A UI copy that still holds the one-entry form must not overwrite the two-entry form a
    /// worker persisted afterwards.
    #[test]
    fn a_stale_one_entry_command_cannot_overwrite_a_newer_two_entry_one() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-autostart-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop_settings.json");
        let two = "SuzakuServer\tcmd-new\nPhoenixServer\tcmd-legacy";
        assert!(DesktopPreferences::persist_daemon_autostart_removed_at(
            &path, two
        ));
        let stale = DesktopPreferences {
            daemon_autostart_removed: Some("cmd-old".to_string()),
            ..DesktopPreferences::default()
        };
        assert!(stale.save_to(&path));
        let back = DesktopPreferences::load_with_notes(&path)
            .0
            .daemon_autostart_removed;
        assert_eq!(
            back.as_deref(),
            Some(two),
            "the worker's newer entries win, none is lost"
        );
        // And the legacy entry the stale copy never knew is kept next to its own.
        let one = DesktopPreferences {
            daemon_autostart_removed: Some("PhoenixServer\tcmd-legacy".to_string()),
            ..DesktopPreferences::default()
        };
        assert!(one.save_to(&path));
        assert_eq!(
            DesktopPreferences::load_with_notes(&path)
                .0
                .daemon_autostart_removed
                .as_deref(),
            Some(two)
        );
        DesktopPreferences::forget_persisted_daemon_autostart(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_removed_daemon_autostart_command_is_remembered_until_it_is_written_back() {
        use crate::tray_app::{DaemonAutostartChange, LoginItemOutcome};
        use rune::LoginItemStatus;
        let mut s = DesktopState::default();
        let command = r#""C:\Suzaku\suzakud.exe""#.to_string();
        let landed = |s: &mut DesktopState, change| {
            let mut outcome = LoginItemOutcome::observed(LoginItemStatus::Enabled);
            outcome.daemon = change;
            s.login_item_job = Some(Arc::new(Mutex::new(Some(outcome))));
            assert!(s.drain_login_item_job());
        };
        landed(
            &mut s,
            DaemonAutostartChange::Removed {
                command: command.clone(),
            },
        );
        assert_eq!(
            s.prefs.daemon_autostart_removed.as_deref(),
            Some(command.as_str())
        );
        // It survives a restart (the preference is persisted).
        let saved = serde_json::to_string(&s.prefs).unwrap();
        let back: DesktopPreferences = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            back.daemon_autostart_removed,
            s.prefs.daemon_autostart_removed
        );
        landed(&mut s, DaemonAutostartChange::Restored);
        assert_eq!(s.prefs.daemon_autostart_removed, None);
        // Old preference files without the field still load.
        let old: DesktopPreferences = serde_json::from_str("{}").unwrap();
        assert_eq!(old.daemon_autostart_removed, None);
    }

    #[test]
    fn a_failed_login_item_turns_start_at_boot_back_off_with_a_note() {
        let mut s = DesktopState::default();
        s.prefs.start_at_boot = true;
        let slot: JobSlot<crate::tray_app::LoginItemOutcome> =
            Arc::new(Mutex::new(Some(crate::tray_app::LoginItemOutcome {
                daemon: Default::default(),
                requested: true,
                result: Err("access denied".to_string()),
                observed: false,
            })));
        s.login_item_job = Some(slot);
        assert!(s.drain_login_item_job());
        assert!(!s.prefs.start_at_boot, "the toggle never lies");
        let note = s.login_item_status_note.clone().expect("note");
        assert!(note.contains("access denied"));
        assert_eq!(s.status_toast.as_deref(), Some(note.as_str()));
    }

    #[test]
    fn sync_from_eagle_needs_an_adopted_library_and_write_access() {
        let mut s = DesktopState::default();
        assert!(!s.has_adopted_eagle_library());
        s.request_eagle_sync();
        assert!(s.eagle_sync_job.is_none());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("adopted Eagle library")
        );

        s.live_library = Some(test_adopted_eagle_library("gate"));
        assert!(s.has_adopted_eagle_library());
        s.prefs.read_only_mode = true;
        s.request_eagle_sync();
        assert!(s.eagle_sync_job.is_none());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Read-only mode is on")
        );

        // Launch auto-sync stays quiet when it cannot run.
        s.status_toast = None;
        s.auto_sync_eagle_on_launch();
        assert!(s.eagle_sync_job.is_none());
        assert!(s.status_toast.is_none());
    }

    /// Polls until the sync in flight lands. The bound only catches a real hang: a sync over a
    /// temp library takes milliseconds alone but can be starved for seconds when the whole
    /// suite runs on a few cores, so it must not be a tight timing assertion.
    fn wait_for_eagle_sync(s: &mut DesktopState) {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while std::time::Instant::now() < deadline {
            if s.drain_eagle_sync_job() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("eagle sync never finished");
    }

    #[test]
    fn sync_from_eagle_runs_off_thread_and_reports_the_result() {
        let mut s = DesktopState {
            live_library: Some(test_adopted_eagle_library("run")),
            ..DesktopState::default()
        };
        s.start_eagle_sync(|_, _| Ok(EagleSyncSummary::default()), false);
        assert!(s.eagle_sync_job.is_some());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .starts_with("Syncing from")
        );
        // A second request while one runs is refused.
        s.request_eagle_sync();
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Already syncing from Eagle…")
        );
        wait_for_eagle_sync(&mut s);
        assert!(s.eagle_sync_job.is_none());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Already up to date with Eagle")
        );

        s.start_eagle_sync(
            |_, _| {
                Ok(EagleSyncSummary {
                    added: 3,
                    updated: 1,
                    folders_synced: 0,
                    skipped: 2,
                    folder_counts: Some(Vec::new()),
                    ..EagleSyncSummary::default()
                })
            },
            false,
        );
        wait_for_eagle_sync(&mut s);
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Synced: 3 added · 1 updated")
        );

        // Wired incremental Eagle sync: an empty adopted library reports up-to-date.
        s.request_eagle_sync();
        wait_for_eagle_sync(&mut s);
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Already up to date with Eagle")
        );

        // A failing runner surfaces the error cleanly.
        s.start_eagle_sync(|_, _| Err("disk offline".to_string()), false);
        wait_for_eagle_sync(&mut s);
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Eagle sync failed: disk offline")
        );
    }

    #[test]
    fn launch_auto_sync_is_silent_on_errors_and_respects_the_preference() {
        let mut s = DesktopState {
            live_library: Some(test_adopted_eagle_library("auto")),
            ..DesktopState::default()
        };
        s.prefs.eagle_auto_sync = false;
        s.auto_sync_eagle_on_launch();
        assert!(s.eagle_sync_job.is_none());
        s.prefs.eagle_auto_sync = true;
        s.start_eagle_sync(|_, _| Err("disk offline".to_string()), true);
        assert!(s.eagle_sync_job.is_some());
        assert!(s.status_toast.is_none(), "auto-sync starts quietly");
        wait_for_eagle_sync(&mut s);
        assert!(
            s.status_toast.is_none(),
            "an automatic sync error stays quiet"
        );
        assert!(!s.eagle_sync_auto);
    }

    #[test]
    fn eagle_watch_inbox_drains_and_announces_folder_and_item_changes() {
        let mut s = DesktopState::default();
        s.eagle_watch_inbox.lock().unwrap().push(EagleSyncSummary {
            added: 2,
            updated: 0,
            folders_synced: 1,
            skipped: 0,
            structure_changed: true,
            announce: Some(Box::new(EagleSyncSummary {
                added: 2,
                folders_synced: 1,
                ..EagleSyncSummary::default()
            })),
            ..EagleSyncSummary::default()
        });
        assert!(s.drain_eagle_sync_job());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Synced: 2 added · 0 updated · 1 folder")
        );
        assert!(!s.drain_eagle_sync_job(), "inbox was emptied");
    }

    // ── Eagle sync lifecycle ────────────────────────────────────────────────────────────

    /// One flag per test: the tests run in parallel, and a shared flag would let one test's
    /// worker satisfy (or have its reset clobbered by) the other's.
    static READ_ONLY_RUNNER_SAW_CANCEL: AtomicBool = AtomicBool::new(false);
    static SWITCH_RUNNER_SAW_CANCEL: AtomicBool = AtomicBool::new(false);

    /// A sync that only ends when it is cancelled (or after a generous bound).
    fn blocking_runner_until_cancel(
        cancel: &AtomicBool,
        saw_cancel: &AtomicBool,
    ) -> Result<EagleSyncSummary, String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while std::time::Instant::now() < deadline {
            if cancel.load(Ordering::Acquire) {
                saw_cancel.store(true, Ordering::Release);
                return Ok(EagleSyncSummary::default());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("never cancelled".to_string())
    }

    fn read_only_blocking_runner(
        _: &LiveLibrary,
        cancel: &AtomicBool,
    ) -> Result<EagleSyncSummary, String> {
        blocking_runner_until_cancel(cancel, &READ_ONLY_RUNNER_SAW_CANCEL)
    }

    fn switch_blocking_runner(
        _: &LiveLibrary,
        cancel: &AtomicBool,
    ) -> Result<EagleSyncSummary, String> {
        blocking_runner_until_cancel(cancel, &SWITCH_RUNNER_SAW_CANCEL)
    }

    fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while std::time::Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn read_only_mode_cancels_the_running_sync_and_catches_up_when_it_ends() {
        READ_ONLY_RUNNER_SAW_CANCEL.store(false, Ordering::Release);
        let mut s = DesktopState {
            live_library: Some(test_adopted_eagle_library("ro-cancel")),
            ..DesktopState::default()
        };
        s.prefs.read_only_mode = false;
        s.start_eagle_sync(read_only_blocking_runner, false);
        assert!(s.eagle_sync_job.is_some());

        s.toggle_read_only_mode();
        assert!(s.is_read_only());
        assert!(
            s.eagle_sync_job.is_none(),
            "the job is dropped with Read-Only on"
        );
        assert!(s.eagle_sync_cancel.load(Ordering::Acquire));
        wait_for("the worker to see the cancel", || {
            READ_ONLY_RUNNER_SAW_CANCEL.load(Ordering::Acquire)
        });
        // Nothing may start while locked …
        s.auto_sync_eagle_on_launch();
        assert!(s.eagle_sync_job.is_none());

        // … and turning it off catches up quietly.
        s.toggle_read_only_mode();
        assert!(!s.is_read_only());
        assert!(
            s.eagle_sync_job.is_some(),
            "catch-up sync after Read-Only ends"
        );
        assert!(s.eagle_sync_auto, "quiet");
        wait_for_eagle_sync(&mut s);
    }

    #[test]
    fn switching_library_stops_the_old_sync_and_syncs_the_new_library() {
        SWITCH_RUNNER_SAW_CANCEL.store(false, Ordering::Release);
        let mut s = DesktopState {
            live_library: Some(test_adopted_eagle_library("switch-a")),
            ..DesktopState::default()
        };
        s.start_eagle_sync(switch_blocking_runner, true);
        let other = test_adopted_eagle_library("switch-b");
        s.switch_to_library_and_wait(other.db_path.clone())
            .expect("switch");
        wait_for("the old worker to see the cancel", || {
            SWITCH_RUNNER_SAW_CANCEL.load(Ordering::Acquire)
        });
        assert!(
            s.eagle_sync_job.is_some(),
            "the new library gets its own catch-up sync"
        );
        wait_for_eagle_sync(&mut s);
    }

    #[test]
    fn dropping_desktop_state_cancels_and_joins_eagle_sync_releasing_database_lease() {
        static DROP_RUNNER_SAW_CANCEL: AtomicBool = AtomicBool::new(false);
        fn drop_blocking_runner(
            _: &LiveLibrary,
            cancel: &AtomicBool,
        ) -> Result<EagleSyncSummary, String> {
            blocking_runner_until_cancel(cancel, &DROP_RUNNER_SAW_CANCEL)
        }

        DROP_RUNNER_SAW_CANCEL.store(false, Ordering::Release);
        let lib = test_adopted_eagle_library("drop-lease");
        let weak = Arc::downgrade(&lib);
        let mut s = DesktopState {
            live_library: Some(lib),
            ..DesktopState::default()
        };
        s.start_eagle_sync(drop_blocking_runner, true);
        assert!(s.eagle_sync_job.is_some());
        drop(s);
        assert!(DROP_RUNNER_SAW_CANCEL.load(Ordering::Acquire));
        assert!(
            weak.upgrade().is_none(),
            "LiveLibrary and its DatabaseLease must be released before DesktopState drop returns"
        );
    }

    #[test]
    fn turning_the_watcher_off_never_waits_for_its_thread() {
        let mut s = DesktopState {
            live_library: Some(test_adopted_eagle_library("watch-off")),
            ..DesktopState::default()
        };
        s.eagle_watcher_enabled = true;
        s.sync_eagle_watcher();
        assert!(
            s.eagle_watcher.is_some(),
            "no disk access needed to start it"
        );
        let started = std::time::Instant::now();
        s.prefs.read_only_mode = true;
        s.sync_eagle_watcher();
        assert!(s.eagle_watcher.is_none());
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_settings_status_line_reports_what_the_live_watcher_is_doing() {
        let mut s = DesktopState {
            live_library: Some(test_adopted_eagle_library("watch-status")),
            ..DesktopState::default()
        };
        s.prefs.eagle_auto_sync = false;
        assert_eq!(
            s.eagle_watcher_status(),
            None,
            "auto-sync off: nothing to say"
        );
        s.prefs.eagle_auto_sync = true;
        assert!(
            s.eagle_watcher_status().unwrap().contains("not running"),
            "no watcher yet"
        );
        s.eagle_watcher_enabled = true;
        s.sync_eagle_watcher();
        // The test library's root does not exist on disk: the thread keeps trying and says so.
        wait_for("the watcher to report its state", || {
            s.eagle_watcher_status()
                .is_some_and(|t| t.contains("reconnecting") || t.contains("watching"))
        });
        s.prefs.read_only_mode = true;
        assert!(s.eagle_watcher_status().unwrap().contains("Read-Only"));
    }

    #[test]
    fn item_only_deliveries_update_folder_counts_without_reloading_the_tree() {
        let mut s = DesktopState {
            live_library: Some(test_adopted_eagle_library("deliver")),
            folders: vec![folder(1, None, 0), folder(2, Some(1), 0)],
            ..DesktopState::default()
        };
        s.folder_meta
            .insert(FolderId(1), FolderDisplayMeta::default());
        s.folder_meta
            .insert(FolderId(2), FolderDisplayMeta::default());
        let before_folders = s.folders.len();
        s.eagle_watch_inbox.lock().unwrap().push(EagleSyncSummary {
            added: 4,
            folder_counts: Some(vec![(FolderId(2), 4)]),
            ..EagleSyncSummary::default()
        });
        // A mid-burst delivery: applied quietly.
        assert!(s.drain_eagle_sync_job());
        assert_eq!(s.folder_meta[&FolderId(2)].direct_item_count, 4);
        assert_eq!(s.folder_meta[&FolderId(1)].recursive_item_count, 4);
        assert_eq!(s.folders.len(), before_folders, "no tree reload happened");
        assert!(s.status_toast.is_none(), "no toast mid-burst");

        // The burst ends: one summary of the whole burst.
        s.eagle_watch_inbox.lock().unwrap().push(EagleSyncSummary {
            added: 1,
            folder_counts: Some(vec![(FolderId(2), 5)]),
            announce: Some(Box::new(EagleSyncSummary {
                added: 5,
                updated: 2,
                trashed: 1,
                ..EagleSyncSummary::default()
            })),
            ..EagleSyncSummary::default()
        });
        assert!(s.drain_eagle_sync_job());
        assert_eq!(s.folder_meta[&FolderId(2)].direct_item_count, 5);
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Synced: 5 added · 2 updated · 1 removed at the source")
        );
    }

    #[test]
    fn a_folder_eagle_just_created_gets_its_count_after_the_tree_reload() {
        let lib = test_adopted_eagle_library("new-folder");
        let created = lib.create_folder("From Eagle", None).expect("folder");
        let mut s = DesktopState {
            live_library: Some(lib),
            ..DesktopState::default()
        };
        s.eagle_watch_inbox.lock().unwrap().push(EagleSyncSummary {
            added: 7,
            folders_synced: 1,
            structure_changed: true,
            folder_counts: Some(vec![(created.id, 7)]),
            ..EagleSyncSummary::default()
        });
        assert!(s.drain_eagle_sync_job());
        assert!(
            s.folders.iter().any(|f| f.id == created.id),
            "tree reloaded"
        );
        assert_eq!(s.folder_meta[&created.id].direct_item_count, 7);
    }

    #[test]
    fn a_synced_folder_tree_loads_off_the_ui_thread_and_a_new_tag_only_reloads_tags() {
        let lib = test_adopted_eagle_library("tree-async");
        let created = lib.create_folder("From Eagle", None).expect("folder");
        let mut s = DesktopState {
            live_library: Some(lib.clone()),
            ..DesktopState::default()
        };
        s.waker = Some(Arc::new(|| {}));
        s.eagle_watch_inbox.lock().unwrap().push(EagleSyncSummary {
            added: 7,
            folders_synced: 1,
            structure_changed: true,
            folder_counts: Some(vec![(created.id, 7)]),
            ..EagleSyncSummary::default()
        });
        assert!(s.drain_eagle_sync_job());
        assert!(
            !s.folders.iter().any(|f| f.id == created.id),
            "the UI thread did not read the tree: it arrives from the worker"
        );
        wait_for("the tree delivery", || {
            s.drain_aux();
            s.folders.iter().any(|f| f.id == created.id)
        });
        assert_eq!(
            s.folder_meta[&created.id].direct_item_count, 7,
            "the counts the sync computed are laid over the tree that was read before them"
        );

        // A new tag alone: the catalog is re-read, the folder tree is not.
        phoenix_db::PhoenixDb::open(&lib.db_path)
            .unwrap()
            .conn()
            .execute(
                "INSERT INTO tags (name, group_id) VALUES ('fresh-tag', NULL)",
                [],
            )
            .unwrap();
        let tree_generation = s.tree_generation;
        s.eagle_watch_inbox.lock().unwrap().push(EagleSyncSummary {
            added: 1,
            tags_changed: true,
            folder_counts: Some(Vec::new()),
            ..EagleSyncSummary::default()
        });
        assert!(s.drain_eagle_sync_job());
        wait_for("the tag catalog delivery", || {
            s.drain_aux();
            s.tag_catalog.values().any(|t| t.name == "fresh-tag")
        });
        assert_eq!(
            s.tree_generation, tree_generation,
            "no tree reload was requested"
        );
    }

    #[test]
    fn a_stale_start_at_boot_preference_is_corrected_from_the_observed_login_item() {
        use rune::LoginItemStatus;
        let mut s = DesktopState::default();
        s.prefs.start_at_boot = true;
        // The system says the entry is gone (removed in Task Manager): the toggle follows, quietly.
        s.login_item_job = Some(Arc::new(Mutex::new(Some(
            crate::tray_app::LoginItemOutcome::observed(LoginItemStatus::Disabled),
        ))));
        assert!(s.drain_login_item_job());
        assert!(!s.prefs.start_at_boot);
        assert!(s.status_toast.is_none(), "an observation is not an error");

        s.login_item_job = Some(Arc::new(Mutex::new(Some(
            crate::tray_app::LoginItemOutcome::observed(LoginItemStatus::Enabled),
        ))));
        assert!(s.drain_login_item_job());
        assert!(s.prefs.start_at_boot);
        assert!(s.status_toast.is_none());

        s.reconcile_start_at_boot();
        assert!(
            s.login_item_job.is_some(),
            "reads the system state off the UI thread"
        );
    }

    #[test]
    fn a_new_list_asks_for_the_strip_summary_again_even_when_the_catalogue_stamp_is_unchanged() {
        let mut s = DesktopState::default();
        let summary = ScopeSummary {
            folder: FolderId(2),
            items: 6,
            unseen: 6,
            latest: None,
        };
        s.scope_summary = Some(summary);
        s.scope_request = Some((FolderId(2), 7));
        s.after_list_installed();
        assert_eq!(
            s.scope_request, None,
            "the next poll re-asks for the same stamp"
        );
        assert_eq!(
            s.scope_summary,
            Some(summary),
            "the strip keeps its last good value"
        );
    }

    #[test]
    fn exif_backfill_done_refreshes_typed_gps_search_queries() {
        for q in ["has:gps", "-has:gps", "bbox:35,139,36,140"] {
            let mut s = DesktopState {
                search_query: q.into(),
                ..DesktopState::default()
            };
            assert!(s.extra.exif.is_empty());
            s.aux_inbox
                .lock()
                .unwrap()
                .push(AuxDelivery::ExifBackfillDone);
            assert!(
                s.drain_aux(),
                "ExifBackfillDone must trigger refresh for typed GPS query `{q}`"
            );
        }

        // Plain non-GPS search query must NOT trigger an unnecessary refresh.
        let mut plain = DesktopState {
            search_query: "sunset".into(),
            ..DesktopState::default()
        };
        plain
            .aux_inbox
            .lock()
            .unwrap()
            .push(AuxDelivery::ExifBackfillDone);
        assert!(!plain.drain_aux());
    }

    #[test]
    fn refresh_counts_and_tag_recursive_counts_use_separate_workers_and_both_deliver() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-split-workers-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.conn()
                .execute_batch(
                    "INSERT INTO tags (id, name, parent_id) VALUES (1, 'parent', NULL), (2, 'child', 1);
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (1, 'e1', 'shot', 'jpg', 'image', 100, 1, 1, NULL);
                     INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 2, 0, 'user', 1);",
                )
                .unwrap();
        }

        let lib = crate::library::LiveLibrary::open(&db_path).expect("live");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        // from_library must NOT synchronously compute tag_recursive_counts on the UI thread (H2).
        assert!(
            s.tag_recursive_counts.is_empty(),
            "from_library must defer tag_recursive_counts to background worker"
        );

        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_c = Arc::clone(&wakes);
        s.waker = Some(Arc::new(move || {
            wakes_c.fetch_add(1, Ordering::AcqRel);
        }));

        // Zero out counts, then trigger refresh_counts + refresh_tag_recursive_counts back-to-back.
        s.total_items = 0;
        s.refresh_counts();
        s.refresh_tag_recursive_counts();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut got_counts = false;
        let mut got_tag_counts = false;
        while std::time::Instant::now() < deadline && !(got_counts && got_tag_counts) {
            if s.drain_aux() {
                if s.total_items == 1 {
                    got_counts = true;
                }
                if s.tag_recursive_counts.get(&TagId(1)) == Some(&1)
                    && s.tag_recursive_counts.get(&TagId(2)) == Some(&1)
                {
                    got_tag_counts = true;
                }
            }
            if !(got_counts && got_tag_counts) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert!(
            got_counts,
            "Counts delivery must not be cancelled by TagRecursiveCounts"
        );
        assert!(
            got_tag_counts,
            "TagRecursiveCounts delivery must land independently"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tag_add_remove_and_undo_refresh_tag_recursive_counts_and_tag_picker() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-tag-add-remove-counts-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.conn()
                .execute_batch(
                    "INSERT INTO tags (id, name, parent_id) VALUES (1, 'lighting', NULL), (2, 'rim', 1);
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES
                       (1, 'e1', 'one', 'jpg', 'image', 100, 1, 1, NULL),
                       (2, 'e2', 'two', 'jpg', 'image', 100, 2, 2, NULL);
                     INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 1, 0, 'user', 1);",
                )
                .unwrap();
        }

        let lib = crate::library::LiveLibrary::open(&db_path).expect("live");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        s.refresh_tag_recursive_counts();
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&1));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), None);

        // Add child tag `rim` by name to item 2 -> both `rim` (1) and parent `lighting` (2) update.
        assert_eq!(s.apply_items_add_tag(&[ItemId(2)], "rim"), Some(TagId(2)));
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&2));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), Some(&1));

        // Tag picker rows immediately reflect the fresh recursive counts.
        s.filter_ui.kind = crate::filter_ui::FilterKind::Tags;
        s.refresh_filter_tag_rows();
        let row_count = |name: &str| {
            s.filter_ui
                .tag_rows
                .iter()
                .find(|r| r.name == name)
                .map(|r| r.count)
        };
        assert_eq!(row_count("lighting"), Some(2));
        assert_eq!(row_count("rim"), Some(1));

        // Remove `rim` from item 2 -> counts drop back to {lighting: 1}.
        assert!(s.apply_items_remove_tag(&[ItemId(2)], TagId(2)));
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&1));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), None);

        // Undo remove -> counts return to {lighting: 2, rim: 1}.
        assert!(s.undo_last_edit());
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&2));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), Some(&1));

        // Redo remove -> counts drop again.
        assert!(s.redo_last_edit());
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&1));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), None);

        // Add by tag id -> counts update again.
        assert_eq!(s.apply_items_add_tag_id(&[ItemId(2)], TagId(2)), Some(1));
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&2));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), Some(&1));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_tag_recursive_counts_delivery_is_dropped_after_relock() {
        let mut s = DesktopState {
            tag_counts_generation: 3,
            ..DesktopState::default()
        };
        // Clear (as triggered on lock/relock) bumps the generation so an in-flight pre-lock
        // result stamped with generation 3 is dropped on delivery.
        s.clear_tag_recursive_counts();
        let current_gen = s.tag_counts_generation;
        assert_eq!(current_gen, 4);

        let mut stale = HashMap::new();
        stale.insert(TagId(1), 2);
        stale.insert(TagId(2), 1);
        s.aux_inbox
            .lock()
            .unwrap()
            .push(AuxDelivery::TagRecursiveCounts {
                generation: 3,
                counts: stale,
            });
        assert!(!s.drain_aux());
        assert!(
            s.tag_recursive_counts.is_empty(),
            "stale pre-lock TagRecursiveCounts must not repopulate counts"
        );

        let mut fresh = HashMap::new();
        fresh.insert(TagId(1), 1);
        s.aux_inbox
            .lock()
            .unwrap()
            .push(AuxDelivery::TagRecursiveCounts {
                generation: current_gen,
                counts: fresh,
            });
        assert!(s.drain_aux());
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&1));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), None);
    }

    #[test]
    fn library_switch_delivers_new_tag_recursive_counts_with_waker() {
        let base = std::env::temp_dir().join(format!(
            "phoenix-switch-tag-counts-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let db_a = dir_a.join("library.db");
        let db_b = dir_b.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_a).expect("open a");
            db.conn()
                .execute_batch(
                    "INSERT INTO tags (id, name, parent_id) VALUES (1, 'a_parent', NULL);
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (1, 'ea1', 'one', 'jpg', 'image', 100, 1, 1, NULL);
                     INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 1, 0, 'user', 1);",
                )
                .unwrap();
        }
        {
            let db = phoenix_db::PhoenixDb::open(&db_b).expect("open b");
            db.conn()
                .execute_batch(
                    "INSERT INTO tags (id, name, parent_id) VALUES (10, 'b_parent', NULL), (11, 'b_child', 10);
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES
                       (1, 'eb1', 'one', 'jpg', 'image', 100, 1, 1, NULL),
                       (2, 'eb2', 'two', 'jpg', 'image', 100, 2, 2, NULL);
                     INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 10, 0, 'user', 1), (2, 11, 0, 'user', 2);",
                )
                .unwrap();
        }

        let lib_a = Arc::new(crate::library::LiveLibrary::open(&db_a).expect("live a"));
        let boot_a = lib_a.bootstrap().expect("boot a");
        let mut s = DesktopState::from_library(lib_a, boot_a);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_c = Arc::clone(&wakes);
        s.waker = Some(Arc::new(move || {
            wakes_c.fetch_add(1, Ordering::AcqRel);
        }));
        s.refresh_tag_recursive_counts();
        let wait_for = |state: &mut DesktopState, pred: &dyn Fn(&DesktopState) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline && !pred(state) {
                let _ = state.drain_aux();
                if !pred(state) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            assert!(pred(state), "timed out waiting for tag_recursive_counts");
        };
        wait_for(&mut s, &|st| {
            st.tag_recursive_counts.get(&TagId(1)) == Some(&1)
        });

        // Switch to library B with the waker already live: B's async counts must land (not be
        // dropped by generation bump ordering).
        let lib_b = Arc::new(crate::library::LiveLibrary::open(&db_b).expect("live b"));
        let boot_b = lib_b.bootstrap().expect("boot b");
        s.install_library(lib_b, boot_b);
        wait_for(&mut s, &|st| {
            st.tag_recursive_counts.get(&TagId(10)) == Some(&2)
                && st.tag_recursive_counts.get(&TagId(11)) == Some(&1)
        });
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), None);

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn nav_history_restores_filters_and_exclude_removes_tag_from_any_group() {
        let mut s = DesktopState::default();
        s.tag_catalog.insert(
            TagId(1),
            TagDisplayInfo {
                name: "Alpha".into(),
                group: "General".into(),
            },
        );
        s.tag_catalog.insert(
            TagId(2),
            TagDisplayInfo {
                name: "Beta".into(),
                group: "General".into(),
            },
        );
        s.tag_catalog.insert(
            TagId(3),
            TagDisplayInfo {
                name: "Gamma".into(),
                group: "General".into(),
            },
        );

        // Start with no filter, click sidebar tag 1, then press Back -> filter is undone cleanly.
        assert!(s.filter.tags.is_empty());
        s.apply_sidebar_tag_filter(TagId(1), false);
        assert_eq!(
            s.filter.tags,
            vec![phoenix_core::TagPredicate::Has(TagId(1))]
        );
        assert!(s.can_navigate_back());
        s.navigate_back();
        assert!(
            s.filter.tags.is_empty(),
            "Back must cleanly undo a sidebar tag click"
        );

        // Excluding a tag that sits inside an AnyOf group removes it from AnyOf cleanly.
        s.filter.tags = vec![phoenix_core::TagPredicate::AnyOf(vec![
            TagId(1),
            TagId(2),
            TagId(3),
        ])];
        s.exclude_sidebar_tag_filter(TagId(2), false);
        assert_eq!(
            s.filter.tags,
            vec![
                phoenix_core::TagPredicate::AnyOf(vec![TagId(1), TagId(3)]),
                phoenix_core::TagPredicate::Not(TagId(2)),
            ]
        );
    }

    #[test]
    fn stale_aux_deliveries_drop_without_clobbering_newer_state() {
        let mut s = DesktopState::default();
        s.tag_catalog.insert(
            TagId(99),
            TagDisplayInfo {
                name: "Current".into(),
                group: "General".into(),
            },
        );
        s.tag_catalog_generation = 5;
        s.covers_generation.store(5, Ordering::Release);
        s.viewer_path_generation.store(5, Ordering::Release);
        s.tags_browser_rev = 5;
        s.tags_browser_loading = true;
        s.viewer_path_requests[0].set(Some((ItemId(1), std::time::Instant::now())));

        {
            let mut inbox = s.aux_inbox.lock().unwrap();
            inbox.push(AuxDelivery::TagCatalog {
                generation: 4,
                catalog: HashMap::new(),
                groups: Vec::new(),
                members: HashMap::new(),
                parents: HashMap::new(),
            });
            inbox.push(AuxDelivery::Covers {
                generation: 4,
                requested: vec![FolderId(1)],
                covers: HashMap::from([(FolderId(1), PathBuf::from("/stale.jpg"))]),
            });
            inbox.push(AuxDelivery::ViewerPath {
                generation: 4,
                pane: 0,
                id: ItemId(1),
                path: Some(PathBuf::from("/stale-orig.jpg")),
            });
            inbox.push(AuxDelivery::TagsBrowser {
                rev: 4,
                entries: Vec::new(),
                colors: HashMap::new(),
            });
        }
        s.drain_aux();

        assert!(
            s.tag_catalog.contains_key(&TagId(99)),
            "stale TagCatalog dropped"
        );
        assert!(
            s.folder_meta
                .get(&FolderId(1))
                .and_then(|m| m.cover_path.as_ref())
                .is_none(),
            "stale Covers dropped"
        );
        assert!(
            s.viewer_paths.borrow().is_empty(),
            "stale ViewerPath dropped"
        );
        assert!(
            s.tags_browser_loading,
            "stale TagsBrowser result must not clear tags_browser_loading"
        );
    }

    #[test]
    fn cancel_export_preserves_cancelling_banner_and_detail_err_fails_closed_when_locked() {
        // 1. Queued AuxDelivery::Progress must not overwrite "Cancelling export…".
        let mut s = DesktopState {
            task_busy: true,
            progress_cancellable: true,
            progress_banner: Some(("Exporting 1 of 10…".into(), 0.1)),
            ..DesktopState::default()
        };
        s.cancel_active_export();
        assert_eq!(
            s.progress_banner.as_ref().map(|(l, _)| l.as_str()),
            Some("Cancelling export…")
        );
        s.aux_inbox.lock().unwrap().push(AuxDelivery::Progress {
            label: "Exporting 2 of 10…".into(),
            fraction: 0.2,
        });
        s.drain_aux();
        assert_eq!(
            s.progress_banner.as_ref().map(|(l, _)| l.as_str()),
            Some("Cancelling export…"),
            "queued progress updates must not clobber Cancelling export banner"
        );

        // 2. AuxDelivery::Detail Err fails closed when locked folders exist.
        s.folders = vec![phoenix_core::Folder {
            id: FolderId(10),
            eagle_id: Some(phoenix_core::EagleId("F10".into())),
            parent_id: None,
            name: "Vault".into(),
            description: None,
            tags: Vec::new(),
            cover_item_id: None,
            pinned: false,
            sort_order: 0,
            modified_at_ms: 1,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
        }];
        s.touch_folder_tree();
        s.selected_item = Some(ItemId(5));
        s.multi_selection.insert(ItemId(5));
        s.inspector_extra = Some(InspectorExtraMeta::default());
        s.detail_generation.store(7, Ordering::SeqCst);
        s.aux_inbox.lock().unwrap().push(AuxDelivery::Detail {
            generation: 7,
            id: ItemId(5),
            result: Box::new(Err("db busy".into())),
        });
        s.drain_aux();
        assert_eq!(
            s.selected_item, None,
            "Detail Err must clear selection when locked folders exist"
        );
        assert!(s.selected_item_detail.is_none());
        assert!(s.inspector_extra.is_none());
        assert!(!s.multi_selection.contains(&ItemId(5)));

        // 3. Low 10: save_smart_folders_to_library bumps smart_folders_rev in demo/in-memory mode.
        let rev_before = s.smart_folders_rev;
        assert!(s.save_smart_folders_to_library());
        assert!(s.smart_folders_rev > rev_before);

        // 4. Low 11: Back undoes exclude_sidebar_tag_filter.
        s.tag_catalog.insert(
            TagId(7),
            TagDisplayInfo {
                name: "Draft".into(),
                group: "General".into(),
            },
        );
        s.filter.tags.clear();
        s.exclude_sidebar_tag_filter(TagId(7), false);
        assert_eq!(
            s.filter.tags,
            vec![phoenix_core::TagPredicate::Not(TagId(7))]
        );
        assert!(s.can_navigate_back());
        s.navigate_back();
        assert!(
            s.filter.tags.is_empty(),
            "Back must undo exclude_sidebar_tag_filter"
        );

        // 5. Low 12: In-flight FolderTree with stale tag_catalog_generation keeps newer tag catalog.
        s.tree_generation = 2;
        s.tag_catalog_generation = 10;
        let stale_tree = crate::library::FolderTree {
            folders: s.folders.clone(),
            folder_meta: HashMap::new(),
            tag_catalog: HashMap::new(),
            tag_groups: Vec::new(),
            tag_group_members: HashMap::new(),
            tag_parents: HashMap::new(),
        };
        s.aux_inbox.lock().unwrap().push(AuxDelivery::FolderTree {
            generation: 2,
            tag_catalog_generation: 9,
            snapshot: HashMap::new(),
            result: Box::new(Ok(stale_tree)),
        });
        s.drain_aux();
        assert!(
            s.tag_catalog.contains_key(&TagId(7)),
            "in-flight FolderTree must not clobber a newer TagCatalog"
        );
    }

    #[test]
    fn reveal_toast_suppresses_undo_clears_on_unrelated_toast_and_resets_ttl() {
        let mut s = DesktopState::default();
        let target = PathBuf::from("/tmp/suzaku-board-export.png");

        // (a) Fresh undoable edit + toast_with_reveal in the same poll window offers Reveal, not Undo.
        s.toast_undo_marks += 1;
        s.status_toast_undoable = Some(true);
        s.toast_with_reveal("Exported PNG · 100×100 · board.png".into(), target.clone());
        assert_eq!(s.toast_reveal_target(), Some(&target));
        assert!(!s.status_toast_offers_undo());
        s.tick_status_toast(10.0);
        assert_eq!(s.toast_reveal_target(), Some(&target));
        assert!(!s.status_toast_offers_undo());

        // (c) Identical re-export text refreshes the 6s TTL instead of expiring on the first timer.
        s.tick_status_toast(15.0);
        assert!(s.status_toast.is_some());
        s.toast_with_reveal("Exported PNG · 100×100 · board.png".into(), target.clone());
        s.tick_status_toast(15.5);
        s.tick_status_toast(18.0);
        assert_eq!(s.toast_reveal_target(), Some(&target));
        assert!(s.status_toast.is_some());

        // (b) Overwriting status_toast with an unrelated message clears toast_reveal_path on next tick.
        s.status_toast = Some("Unrelated status".into());
        s.tick_status_toast(19.0);
        assert!(s.toast_reveal_path.is_none());
        assert!(s.toast_reveal_target().is_none());
    }
}
