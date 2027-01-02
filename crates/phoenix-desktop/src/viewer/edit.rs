//! Non-destructive image editing in the viewer: rotate, flip, crop (with a real crop box), reset,
//! "Save as new item", "Export edited copy", a colour picker, stage backgrounds and zoom presets.
//!
//! Edits never touch the original file (an adopted Eagle library may still be in use by another
//! app). They are stored per item in the Suzaku database (`item_edits`) as an orientation plus a
//! crop rectangle in source coordinates, kept in [`DesktopState::item_edits`], and applied
//! wherever the picture is shown. This module owns the editing state, the actions, the key
//! handling and the editing chrome; the maths lives in `phoenix_core::image_edit` and
//! [`crate::crop_geom`], the decoding in [`crate::assets`] and the file writing in
//! [`crate::edit_render`].

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use phoenix_core::{CropRect, ItemEdit};
use rune::Pixels;

use super::*;
use crate::crop_geom::{self, AspectPreset, Grip, PxRect};
use crate::edit_render;
use crate::ops::TaskDone;
use crate::theme as ui;

// ── Icons ──────────────────────────────────────────────────────────────────────────────────

pub(crate) const ROTATE_CCW: Icon = Icon::svg(
    "rotate-ccw",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 2.6-6.4L3 8"/><path d="M3 3v5h5"/></svg>"#,
);
pub(crate) const FLIP_V: Icon = Icon::svg(
    "flip-v",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 12h16"/><path d="M7 8l5-5 5 5H7z"/><path d="M7 16l5 5 5-5H7z"/></svg>"#,
);
const TRANSFORM: Icon = Icon::svg(
    "image-transform",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"><path d="M7 5h10M7 19h10M5 7v10M19 7v10"/><rect x="3" y="3" width="4" height="4" rx="1"/><rect x="17" y="3" width="4" height="4" rx="1"/><rect x="3" y="17" width="4" height="4" rx="1"/><rect x="17" y="17" width="4" height="4" rx="1"/></svg>"#,
);
pub(crate) const CROP: Icon = Icon::svg(
    "crop",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6 2v14a2 2 0 0 0 2 2h14"/><path d="M2 6h14a2 2 0 0 1 2 2v14"/></svg>"#,
);
/// The status message while a crop waits for the picture to decode.
const CROP_LOADING_TOAST: &str = "Loading the image — the crop box opens when it is ready";
/// How long a crop waits for the picture before giving up with an error.
const CROP_LOAD_TIMEOUT: Duration = Duration::from_secs(20);

const NOTE: Icon = Icon::svg(
    "annotation",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 5.5A1.5 1.5 0 0 1 5.5 4h13A1.5 1.5 0 0 1 20 5.5v9a1.5 1.5 0 0 1-1.5 1.5H10l-4 4v-4H5.5A1.5 1.5 0 0 1 4 14.5z"/><path d="M8 9h8M8 12h5"/></svg>"#,
);
const EYEDROPPER: Icon = Icon::svg(
    "eyedropper",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M14.5 6.5l3 3"/><path d="M17.2 3.6a2.1 2.1 0 0 1 3.2 3.2l-1.7 1.7-3.2-3.2z"/><path d="M15.5 5.3L5 15.8 4 20l4.2-1L18.7 8.5"/></svg>"#,
);
const IMAGE_TOOLS: Icon = Icon::svg(
    "image-tools",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="5.5" cy="12" r="1.2"/><circle cx="12" cy="12" r="1.2"/><circle cx="18.5" cy="12" r="1.2"/></svg>"#,
);
const BACKGROUND: Icon = Icon::svg(
    "stage-background",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="4" width="16" height="16" rx="2.5"/><path d="M4 12h8V4M12 20v-8h8"/></svg>"#,
);
const GRAYSCALE: Icon = Icon::svg(
    "viewer-grayscale",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8"/><path d="M12 4a8 8 0 0 1 0 16z" fill="currentColor"/></svg>"#,
);

// ── State ──────────────────────────────────────────────────────────────────────────────────

/// What the stage shows behind a picture (visible through transparent PNGs and WebPs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StageBackground {
    #[default]
    Dark,
    Gray,
    Light,
    Checker,
}

impl StageBackground {
    pub fn label(self) -> &'static str {
        match self {
            StageBackground::Dark => "Dark",
            StageBackground::Gray => "Gray",
            StageBackground::Light => "Light",
            StageBackground::Checker => "Checkerboard",
        }
    }

    pub fn next(self) -> Self {
        match self {
            StageBackground::Dark => StageBackground::Gray,
            StageBackground::Gray => StageBackground::Light,
            StageBackground::Light => StageBackground::Checker,
            StageBackground::Checker => StageBackground::Dark,
        }
    }

    pub fn from_viewer_bg(bg: crate::prefs_ext::ViewerBackground) -> Self {
        use crate::prefs_ext::ViewerBackground;
        match bg {
            ViewerBackground::Dark | ViewerBackground::Black => StageBackground::Dark,
            ViewerBackground::Gray => StageBackground::Gray,
            ViewerBackground::Light => StageBackground::Light,
            ViewerBackground::Checker => StageBackground::Checker,
        }
    }

    pub fn to_viewer_bg(self) -> crate::prefs_ext::ViewerBackground {
        use crate::prefs_ext::ViewerBackground;
        match self {
            StageBackground::Dark => ViewerBackground::Dark,
            StageBackground::Gray => ViewerBackground::Gray,
            StageBackground::Light => ViewerBackground::Light,
            StageBackground::Checker => ViewerBackground::Checker,
        }
    }
}

/// An open tool menu of the viewer's top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditMenu {
    Transform,
    Tools,
    Zoom,
}

/// A drag in progress on the crop box.
#[derive(Debug, Clone, Copy)]
struct CropGesture {
    grip: Grip,
    /// The box when the drag began (resizes are always computed from it).
    start: PxRect,
    /// The box before a *new* box replaced it, restored if the drag is cancelled.
    before: PxRect,
}

/// An open crop: the box is edited in the displayed (rotated, flipped) image's own pixels.
#[derive(Debug, Clone)]
pub struct CropSession {
    pub item: ItemId,
    /// The crop box, in pixels of the displayed, uncropped image.
    pub rect: PxRect,
    pub aspect: AspectPreset,
    /// Size of the displayed, uncropped image in pixels.
    pub bounds: (f32, f32),
    /// The edit as it was when the crop opened (restored by Cancel; its crop seeds the box).
    pub original: ItemEdit,
    gesture: Option<CropGesture>,
}

impl CropSession {
    /// The locked ratio of the chosen preset, if any.
    fn ratio(&self) -> Option<f32> {
        self.aspect.ratio(self.bounds)
    }

    /// Output size of the crop in pixels, worked out exactly as the render does (the same
    /// normalised-fraction rounding and the same axis swap), so the readout never differs from
    /// the exported file by a pixel.
    pub fn pixel_size(&self) -> (u32, u32) {
        let (x, y, w, h) = self.rect.to_norm(self.bounds);
        let edit = ItemEdit {
            crop: None,
            ..self.original
        }
        .with_oriented_crop(CropRect::from_norm(x, y, w, h))
        .normalized();
        let (bw, bh) = (
            self.bounds.0.round().max(1.0) as u32,
            self.bounds.1.round().max(1.0) as u32,
        );
        // `bounds` are the displayed image's size; the render crops the source image.
        let (sw, sh) = if edit.swaps_axes() {
            (bh, bw)
        } else {
            (bw, bh)
        };
        edit.output_size(sw, sh)
    }
}

/// A colour picked from the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PickedColor {
    pub item: ItemId,
    pub rgb: [u8; 3],
}

impl PickedColor {
    pub fn hex(&self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.rgb[0], self.rgb[1], self.rgb[2])
    }
}

/// Everything the viewer's editing tools keep between frames.
#[derive(Debug, Clone, Default)]
pub struct ViewerEditState {
    pub crop: Option<CropSession>,
    pub background: StageBackground,
    /// Non-destructive luminance grayscale view (PureRef value-check mode).
    pub grayscale: bool,
    /// The colour picker is armed: a click on the picture copies the colour under it.
    pub eyedropper: bool,
    pub picked: Option<PickedColor>,
    pub menu: Option<EditMenu>,
    /// Why the stored edits could not be read (the table's state is then *unknown*, not empty):
    /// editing and edited exports stay blocked until a re-read succeeds.
    pub edits_error: Option<String>,
    /// A crop asked for before the picture had decoded (the box's shape comes from the decoded,
    /// EXIF-oriented pixels): it opens by itself once they are there.
    pub pending_crop: Option<ItemId>,
    /// When [`Self::pending_crop`] started waiting, so a picture that never decodes ends in an
    /// error instead of an endless "Loading the image…".
    pub pending_crop_since: Option<Instant>,
    /// Where the grid finds the full picture of cropped items (resolved off the UI thread).
    pub tile_sources: Arc<TileSources>,
}

/// A source-path lookup finished (or is queued) for one item.
#[derive(Debug, Clone)]
enum TileSource {
    Pending,
    Done(Option<PathBuf>, Instant),
}

type ResolveJob = Box<dyn FnOnce() -> Option<PathBuf> + Send>;
/// One queued lookup: the library generation it was asked in, the item, the work, a repaint.
type QueuedLookup = (u64, ItemId, ResolveJob, Option<rune::Waker>);

/// Resolves where the full-size original of a *cropped* item lives, for its grid tile: the
/// lookup is a database query plus disk probes, so it runs on one worker thread and the grid
/// shows the cropped thumbnail until the answer is in (a found path is kept; a missing file is
/// looked for again after [`TileSources::RETRY_MISSING`]). Scoped to the state (and cleared when
/// a library attaches), never process-global.
#[derive(Debug, Default)]
pub struct TileSources {
    entries: Arc<Mutex<HashMap<ItemId, TileSource>>>,
    generation: Arc<AtomicU64>,
    queue: Mutex<Option<mpsc::Sender<QueuedLookup>>>,
}

impl TileSources {
    /// How long a "file not found" answer is trusted.
    pub const RETRY_MISSING: Duration = Duration::from_secs(30);
    /// Entries kept before the map is reset (a grid never shows more than a few hundred).
    const CAP: usize = 20_000;

    /// Forgets every answer (a different library attached); answers still in flight are dropped.
    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// The resolved original of `id`, if known; otherwise `None` while `resolve` runs on the
    /// worker thread (queued once per item), after which `waker` repaints.
    pub fn get_or_request(
        &self,
        id: ItemId,
        resolve: impl FnOnce() -> Option<PathBuf> + Send + 'static,
        waker: Option<rune::Waker>,
    ) -> Option<PathBuf> {
        {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(&id) {
                Some(TileSource::Done(found, at))
                    if found.is_some() || at.elapsed() < Self::RETRY_MISSING =>
                {
                    return found.clone();
                }
                Some(TileSource::Pending) => return None,
                _ => {}
            }
            if map.len() >= Self::CAP {
                map.clear();
            }
            map.insert(id, TileSource::Pending);
        }
        let generation = self.generation.load(Ordering::Acquire);
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.is_none() {
            let (tx, rx) = mpsc::channel::<QueuedLookup>();
            let entries = Arc::clone(&self.entries);
            let current = Arc::clone(&self.generation);
            let spawned = std::thread::Builder::new()
                .name("suzaku-tile-sources".into())
                .spawn(move || {
                    for (generation, id, resolve, waker) in rx {
                        let found = resolve();
                        if current.load(Ordering::Acquire) == generation {
                            entries
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(id, TileSource::Done(found, Instant::now()));
                            if let Some(wake) = waker {
                                wake();
                            }
                        }
                    }
                });
            if spawned.is_err() {
                self.entries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return None;
            }
            *queue = Some(tx);
        }
        if let Some(tx) = queue.as_ref()
            && tx.send((generation, id, Box::new(resolve), waker)).is_err()
        {
            *queue = None;
            self.entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }
        None
    }
}

// ── Pure helpers ───────────────────────────────────────────────────────────────────────────

/// Whether `item` can be edited: a still or animated image (never video, document or audio).
pub fn is_editable(item: &ItemSummary) -> bool {
    matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage)
}

/// The edit the stage should apply to `item` right now: the stored edit, except that an open
/// crop shows the oriented, uncropped picture (the box is drawn on it), and a demo fixture's
/// pre-posed variant ignores edits.
pub fn view_edit(state: &DesktopState, item: &ItemSummary) -> ItemEdit {
    if uses_framed_variant(state, item) {
        return ItemEdit::default();
    }
    let mut edit = state.item_edit(item.id);
    if state
        .viewer_edit
        .crop
        .as_ref()
        .is_some_and(|c| c.item == item.id)
    {
        edit.crop = None;
    }
    edit.normalized()
}

/// Pixel size of what the stage shows for `item` (crop and orientation applied).
pub fn view_dims(state: &DesktopState, item: &ItemSummary) -> (u32, u32) {
    view_edit(state, item).output_size(item.width, item.height)
}

impl DesktopState {
    /// The stored edit of `id` (the identity when it has none).
    pub fn item_edit(&self, id: ItemId) -> ItemEdit {
        self.item_edits.get(&id).copied().unwrap_or_default()
    }

    /// Loads the library's stored edits (called when a library attaches).
    pub fn load_item_edits_from_library(&mut self) {
        self.viewer_edit.tile_sources.clear();
        let Some(lib) = self.live_library.clone() else {
            self.item_edits = HashMap::new();
            self.viewer_edit.edits_error = None;
            return;
        };
        match lib.load_item_edits() {
            Ok(edits) => {
                self.item_edits = edits;
                self.viewer_edit.edits_error = None;
            }
            Err(e) => {
                // Unknown is not empty: show originals but refuse to edit on top of it.
                self.item_edits = HashMap::new();
                self.viewer_edit.edits_error = Some(e.to_string());
                self.status_toast = Some(format!(
                    "Saved image edits could not be read — editing is paused ({e})"
                ));
            }
        }
    }

    /// `true` when the stored edits are known (read successfully, or there is no library). After
    /// a failed read it tries once more; while that still fails it tells the person and `false`
    /// blocks every edit, undo / redo of an edit and edited export.
    pub fn ensure_edits_readable(&mut self) -> bool {
        if self.viewer_edit.edits_error.is_none() {
            return true;
        }
        self.load_item_edits_from_library();
        match &self.viewer_edit.edits_error {
            None => true,
            Some(e) => {
                self.status_toast = Some(format!(
                    "Saved image edits could not be read — editing is paused ({e})"
                ));
                false
            }
        }
    }

    /// The item the editing tools act on: the viewer's selected image.
    fn edit_target(&self) -> Option<ItemSummary> {
        let item = self.store.get_by_id(self.selected_item?)?;
        is_editable(item).then(|| item.clone())
    }

    /// Stores `new` as the edit of `id` with an Undo step. `false` when it could not be saved.
    pub fn record_item_edit(&mut self, id: ItemId, new: ItemEdit, label: &str) -> bool {
        let new = Some(new.normalized()).filter(|e| !e.is_identity());
        let old = self.item_edits.get(&id).copied();
        if old == new {
            return true;
        }
        let redo = crate::undo::Edit::Image(id, new);
        if !self.exec_edit(&redo) {
            return false;
        }
        self.record_undo(label, crate::undo::Edit::Image(id, old), redo);
        true
    }

    /// Applies `change` to the active image's edit as one Undo step.
    fn edit_active(&mut self, label: &str, change: impl FnOnce(ItemEdit) -> ItemEdit) -> bool {
        self.drop_stale_crop();
        let Some(item) = self.edit_target() else {
            return false;
        };
        if self.active_crop().is_some() {
            return false;
        }
        if self.reject_if_item_edit_blocked("edit images") || !self.ensure_edits_readable() {
            return false;
        }
        let next = change(self.item_edit(item.id));
        self.record_item_edit(item.id, next, label)
    }

    /// Whether a rotate / flip / crop would apply right now: a viewer is open on an editable
    /// image and the library is writable (read-only mode answers with a toast when it is tried).
    pub fn can_edit_viewer_image(&self) -> bool {
        self.any_viewer_open() && self.edit_target().is_some()
    }

    /// Starts a crop of the active image from outside the lightbox (the app menu, the command
    /// palette): the crop box is only drawn on the lightbox stage, so that opens first.
    pub fn crop_active_image(&mut self) -> bool {
        let Some(item) = self.edit_target() else {
            return false;
        };
        if !self.viewer_open {
            self.open_viewer(item.id);
        }
        self.begin_crop()
    }

    pub fn edit_rotate_cw(&mut self) -> bool {
        self.edit_active("Rotate", ItemEdit::rotate_cw)
    }

    pub fn edit_rotate_ccw(&mut self) -> bool {
        self.edit_active("Rotate", ItemEdit::rotate_ccw)
    }

    pub fn edit_flip_horizontal(&mut self) -> bool {
        self.edit_active("Flip", ItemEdit::flip_horizontal)
    }

    pub fn edit_flip_vertical(&mut self) -> bool {
        self.edit_active("Flip", ItemEdit::flip_vertical)
    }

    /// Removes every edit of the active image (the original is untouched either way).
    pub fn edit_reset(&mut self) -> bool {
        let Some(item) = self.edit_target() else {
            return false;
        };
        // "No edits" would be a lie while the stored ones cannot be read.
        if !self.ensure_edits_readable() {
            return false;
        }
        let had_grayscale = self.viewer_edit.grayscale;
        if self.item_edit(item.id).is_identity() {
            if had_grayscale {
                self.viewer_edit.grayscale = false;
                clear_grayscale_cache();
                self.status_toast = Some("Grayscale off".to_string());
                return true;
            }
            self.status_toast = Some("This image has no edits".to_string());
            return false;
        }
        let done = self.edit_active("Reset edits", |_| ItemEdit::default());
        if done {
            if self.viewer_edit.grayscale {
                self.viewer_edit.grayscale = false;
                clear_grayscale_cache();
            }
            self.status_toast = Some("Edits reset — the original file was never changed".into());
        }
        done
    }

    // ── Crop ──────────────────────────────────────────────────────────────────────────────

    /// Opens the crop box on the active image. In a live library the box's shape comes from the
    /// decoded (EXIF-oriented) picture, so when that has not decoded yet this asks for it, says
    /// so and returns `false`; the crop then opens by itself (see [`Self::poll_pending_crop`]).
    pub fn begin_crop(&mut self) -> bool {
        self.drop_stale_crop();
        // Every way out below that is not "still waiting for the picture" ends the wait: a stale
        // `pending_crop` would make `poll_pending_crop` call this again every frame.
        self.viewer_edit.pending_crop = None;
        self.viewer_edit.pending_crop_since = None;
        let Some(item) = self.edit_target() else {
            return false;
        };
        if self.active_crop().is_some() || self.viewer_compare_item.is_some() {
            return false;
        }
        if self.reject_if_item_edit_blocked("edit images") || !self.ensure_edits_readable() {
            return false;
        }
        let original = self.item_edit(item.id);
        let shown = ItemEdit {
            crop: None,
            ..original
        };
        let decoded = stage_pixels_size(self, &item, shown);
        if decoded.is_none()
            && self.live_library.is_some()
            && let Some(path) = self.viewer_original_path(item.id)
        {
            // Never guess the shape from the library's size: it may disagree with the picture.
            assets::load_edited_pixels_async(&path, shown.normalized(), self.waker.clone());
            self.viewer_edit.pending_crop = Some(item.id);
            self.viewer_edit.pending_crop_since = Some(Instant::now());
            self.status_toast = Some(CROP_LOADING_TOAST.into());
            return false;
        }
        let (mut w, mut h) = shown.output_size(item.width, item.height);
        // What the stage actually decoded is the truth for the box's shape (the library's size
        // can be missing, or disagree with the decoded picture after EXIF orientation).
        if let Some((pw, ph)) = decoded {
            if w == 0 || h == 0 {
                (w, h) = (pw, ph);
            } else if (pw as f32 / ph as f32 - w as f32 / h as f32).abs() > 0.01 {
                let long = w.max(h) as f32;
                let scale = long / pw.max(ph) as f32;
                w = ((pw as f32 * scale).round() as u32).max(1);
                h = ((ph as f32 * scale).round() as u32).max(1);
            }
        }
        if w == 0 || h == 0 {
            self.status_toast = Some("The image is still loading".to_string());
            return false;
        }
        let bounds = (w as f32, h as f32);
        let rect = match original.crop {
            Some(_) => {
                let c = original.oriented_crop();
                let (x, y, cw, ch) = c.to_norm();
                PxRect::from_norm((x, y, cw, ch), bounds)
            }
            None => PxRect::full(bounds),
        };
        reset_zoom(self);
        self.viewer_edit.eyedropper = false;
        self.viewer_edit.menu = None;
        self.viewer_edit.crop = Some(CropSession {
            item: item.id,
            rect,
            aspect: AspectPreset::Free,
            bounds,
            original,
            gesture: None,
        });
        true
    }

    /// The open crop of the active item, if any.
    pub fn active_crop(&self) -> Option<&CropSession> {
        let id = self.selected_item?;
        self.viewer_edit.crop.as_ref().filter(|c| c.item == id)
    }

    /// The crop session of the active item, mutable.
    fn active_crop_mut(&mut self) -> Option<&mut CropSession> {
        let id = self.selected_item?;
        self.viewer_edit.crop.as_mut().filter(|c| c.item == id)
    }

    /// Drops a crop that no longer belongs to the shown picture (the selection moved to another
    /// item, the viewer closed, the item went away) so it can neither linger invisibly nor be
    /// applied to the wrong picture later. Called wherever the selection changes.
    pub fn drop_stale_crop(&mut self) {
        let selected = self.selected_item;
        let shown = self.any_viewer_open();
        if self
            .viewer_edit
            .crop
            .as_ref()
            .is_some_and(|c| !shown || Some(c.item) != selected)
        {
            self.viewer_edit.crop = None;
        }
        if self
            .viewer_edit
            .pending_crop
            .is_some_and(|id| !shown || Some(id) != selected)
        {
            self.viewer_edit.pending_crop = None;
            self.viewer_edit.pending_crop_since = None;
        }
    }

    /// Ends every crop activity (the viewer closed).
    pub fn end_crop_session(&mut self) {
        self.viewer_edit.crop = None;
        self.viewer_edit.pending_crop = None;
        self.viewer_edit.pending_crop_since = None;
    }

    /// Opens a crop that was waiting for the picture to decode. `true` when the box appeared
    /// (the caller repaints). A picture that cannot be decoded (or takes longer than
    /// [`CROP_LOAD_TIMEOUT`]) ends the wait with an error instead of loading forever.
    pub fn poll_pending_crop(&mut self) -> bool {
        self.drop_stale_crop();
        let Some(id) = self.viewer_edit.pending_crop else {
            return false;
        };
        let Some(item) = self.edit_target() else {
            self.viewer_edit.pending_crop = None;
            self.viewer_edit.pending_crop_since = None;
            return false;
        };
        let shown = ItemEdit {
            crop: None,
            ..self.item_edit(id)
        };
        if stage_pixels_size(self, &item, shown).is_none() {
            let path = self.viewer_original_path(item.id);
            let failed = path
                .as_deref()
                .is_none_or(|p| assets::edited_pixels_failed(p, shown));
            let timed_out = self
                .viewer_edit
                .pending_crop_since
                .is_some_and(|since| since.elapsed() >= CROP_LOAD_TIMEOUT);
            if failed || timed_out {
                self.viewer_edit.pending_crop = None;
                self.viewer_edit.pending_crop_since = None;
                self.status_toast = Some(if failed {
                    "This image could not be read, so it cannot be cropped".to_string()
                } else {
                    "The image took too long to load — try the crop again".to_string()
                });
            }
            return false;
        }
        // Only the "Loading the image…" message is ours to take down.
        if self.status_toast.as_deref() == Some(CROP_LOADING_TOAST) {
            self.status_toast = None;
        }
        self.begin_crop()
    }

    /// Leaves the crop without changing anything.
    pub fn crop_cancel(&mut self) {
        self.viewer_edit.crop = None;
        self.viewer_edit.pending_crop = None;
        self.viewer_edit.pending_crop_since = None;
    }

    /// Chooses an aspect preset and fits the box to it (largest box of that ratio inside the
    /// current one, centred).
    pub fn crop_set_aspect(&mut self, preset: AspectPreset) {
        let Some(session) = self.active_crop_mut() else {
            return;
        };
        session.aspect = preset;
        if let Some(ratio) = session.ratio() {
            session.rect = crop_geom::fit_ratio(session.rect, ratio);
        }
    }

    /// Commits the crop box as the item's crop (one Undo step) and closes the crop. A crop whose
    /// item is no longer shown, or whose edit changed underneath it (an Undo / Redo while it was
    /// open), is dropped instead: its box was drawn on a different picture and writing it back
    /// would resurrect the undone edit.
    pub fn crop_apply(&mut self) -> bool {
        self.drop_stale_crop();
        let Some(session) = self.active_crop().cloned() else {
            self.viewer_edit.crop = None;
            return false;
        };
        self.viewer_edit.crop = None;
        reset_zoom(self);
        if self.item_edit(session.item) != session.original {
            self.status_toast =
                Some("The image changed while cropping — the crop was cancelled".to_string());
            return false;
        }
        let (x, y, w, h) = session.rect.to_norm(session.bounds);
        let oriented = CropRect::from_norm(x, y, w, h);
        let next = ItemEdit {
            crop: None,
            ..session.original
        }
        .with_oriented_crop(oriented);
        self.record_item_edit(session.item, next, "Crop")
    }

    /// Arrow keys in the crop: move (`resize` = false) or resize the box by `step` pixels.
    fn crop_arrow(&mut self, dx: f32, dy: f32, resize: bool) {
        let Some(session) = self.active_crop_mut() else {
            return;
        };
        session.rect = if resize {
            crop_geom::resize_by(session.rect, dx, dy, session.bounds, session.ratio())
        } else {
            crop_geom::nudge(session.rect, dx, dy, session.bounds)
        };
    }

    // ── Annotation, colour picker, background ─────────────────────────────────────────────

    /// The annotation button: opens the info pane and puts the cursor in the item's note.
    pub fn open_annotation(&mut self, tx: &mut Tx) {
        self.viewer_edit.menu = None;
        self.viewer_inspector_open = true;
        tx.focus_when_shown("inspector-note-input", false);
    }

    pub fn toggle_eyedropper(&mut self) {
        if self.active_crop().is_some() {
            return;
        }
        self.viewer_edit.eyedropper = !self.viewer_edit.eyedropper;
        if self.viewer_edit.eyedropper {
            self.comments.drawing = false;
            self.comments.drag = None;
        }
        self.viewer_edit.menu = None;
        self.status_toast = Some(if self.viewer_edit.eyedropper {
            "Colour picker on — click the picture to copy a colour (Esc to stop)".to_string()
        } else {
            "Colour picker off".to_string()
        });
    }

    /// Disarms the viewer colour picker if it is active.
    pub fn exit_eyedropper(&mut self) {
        if self.viewer_edit.eyedropper {
            self.viewer_edit.eyedropper = false;
            self.status_toast = Some("Colour picker off".to_string());
        }
    }

    pub fn cycle_stage_background(&mut self) {
        let next = effective_stage_mode(self).next();
        self.viewer_edit.background = next;
        self.prefs.preview.background = next.to_viewer_bg();
        self.save_prefs();
        self.status_toast = Some(format!("Background: {}", next.label()));
    }

    /// Toggles non-destructive luminance grayscale display in the viewer (PureRef parity).
    /// Has no effect on non-image items (videos, audio, documents), where turning it on is
    /// ignored without showing a misleading toast.
    pub fn toggle_viewer_grayscale(&mut self) {
        if self.viewer_edit.grayscale {
            self.viewer_edit.grayscale = false;
            clear_grayscale_cache();
            self.status_toast = Some("Grayscale off".to_string());
            return;
        }
        if self.edit_target().is_none() {
            return;
        }
        self.viewer_edit.grayscale = true;
        note_grayscale_active_items(self.selected_item, self.viewer_compare_item);
        self.status_toast = Some("Grayscale on".to_string());
    }

    // ── New files: Save as new item, Export edited copy ───────────────────────────────────

    /// The source file and name of the active image if it can be rendered into a new file.
    fn render_source(&mut self) -> Option<(ItemSummary, std::path::PathBuf, ItemEdit)> {
        let item = self.edit_target()?;
        if item.kind != MediaKind::Image {
            self.status_toast =
                Some("Animated images cannot be saved as an edited copy".to_string());
            return None;
        }
        if !self.ensure_edits_readable() {
            return None;
        }
        let edit = self.item_edit(item.id);
        if edit.is_identity() {
            self.status_toast = Some("Edit the image first (rotate, flip or crop)".to_string());
            return None;
        }
        let Some(path) = self.viewer_original_path(item.id) else {
            self.status_toast = Some("The original file could not be found".to_string());
            return None;
        };
        Some((item, path, edit))
    }

    /// "Save as new item": renders the edit into a new image and imports it into the library
    /// (Suzaku's own `uploads/` copy; the original stays exactly as it was).
    pub fn save_edited_as_new_item(&mut self) {
        self.viewer_edit.menu = None;
        if self.reject_if_item_edit_blocked("save a new item") {
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a Suzaku library to save a new item".to_string());
            return;
        }
        let Some((item, path, edit)) = self.render_source() else {
            return;
        };
        if self.reject_if_item_locked(item.id, "save a new item") {
            return;
        }
        let source_id = item.id;
        let locked_folders: std::collections::HashSet<phoenix_core::FolderId> =
            self.locked_folder_ids_set().into_iter().collect();
        let protected_folders = self.all_protected_folder_ids();
        let (name, ext) = (item.name.clone(), item.ext.clone());
        self.run_busy_task("Saving edited copy…", move |lib, _import_folder| {
            let source_folders = match lib.item_folder_ids(source_id) {
                Ok(folders) => folders,
                Err(e) => {
                    return TaskDone::Aborted {
                        message: format!("Could not verify item folders: {e}"),
                    };
                }
            };
            if source_folders
                .iter()
                .any(|fid| locked_folders.contains(fid))
            {
                return TaskDone::Aborted {
                    message: "Unlock the password-protected folder before saving an edited copy"
                        .to_string(),
                };
            }
            // Inherit the source item's folders (never `import_target_folder`, which is `None`
            // outside folder views) and prefer a protected folder as the primary target so an
            // edited copy of a vault photo never lands outside the vault even briefly.
            let primary_folder = source_folders
                .iter()
                .copied()
                .find(|fid| protected_folders.contains(fid))
                .or_else(|| source_folders.first().copied());
            let temp = match edit_render::render_temp_for_import(&path, &edit, &name, &ext) {
                Ok(temp) => temp,
                Err(e) => {
                    return TaskDone::Aborted {
                        message: format!("Could not render the edited copy: {e}"),
                    };
                }
            };
            let report = lib.import_files(std::slice::from_ref(&temp), primary_folder, |_, _| {});
            let _ = std::fs::remove_file(&temp);
            if let Some(dir) = temp.parent() {
                let _ = std::fs::remove_dir(dir);
            }
            if !report.imported.is_empty() {
                for &fid in &source_folders {
                    if Some(fid) != primary_folder {
                        let _ = lib.add_items_to_folder(&report.imported, fid);
                    }
                }
            }
            TaskDone::Import {
                report: Box::new(report),
                folder: primary_folder,
            }
        });
    }

    /// "Export edited copy…": asks where, then writes a new image file there.
    pub fn export_edited_copy(&mut self, tx: &mut Tx) {
        self.viewer_edit.menu = None;
        let Some((item, path, edit)) = self.render_source() else {
            return;
        };
        let format = edit_render::OutFormat::for_source(&item.ext);
        let suggested = edit_render::edited_file_name(&item.name, format);
        let ext = item.ext.clone();
        let fallback_dir = self.default_export_dir();
        let options = rune::FileDialogOptions {
            title: "Export the edited copy as…".to_string(),
            file_name: Some(suggested.clone()),
            ..rune::FileDialogOptions::default()
        }
        .filter("Image", &["png", "jpg", "jpeg", "webp"]);
        tx.save_file(
            options,
            move |s: &mut DesktopState,
                  result: Result<Option<std::path::PathBuf>, rune::FileDialogError>,
                  _tx: &mut Tx| {
                // `confirmed`: the person picked this exact path (the dialog asked about replacing
                // it). The error fallback names a file nobody saw, so it never replaces one.
                let (dest, confirmed) = match result {
                    Ok(Some(dest)) => (dest, true),
                    Ok(None) => return,
                    Err(_) => match fallback_dir {
                        Some(dir) => (dir.join(&suggested), false),
                        None => return,
                    },
                };
                s.write_edited_copy(path, edit, dest, ext, confirmed);
            },
        );
    }

    /// Renders `edit` of `src` to `dest`, off the UI thread. See [`edit_render::render_to_path`]
    /// for what `confirmed` allows; the adopted library and Suzaku's uploads are never written.
    pub(crate) fn write_edited_copy(
        &mut self,
        src: std::path::PathBuf,
        edit: ItemEdit,
        dest: std::path::PathBuf,
        ext: String,
        confirmed: bool,
    ) {
        self.run_busy_task("Exporting edited copy…", move |lib, _folder| {
            let mut forbidden = vec![lib.uploads_dir()];
            forbidden.extend(lib.library_root.clone());
            match edit_render::render_to_path(&src, &edit, &dest, &ext, &forbidden, confirmed) {
                Ok(done) => TaskDone::Export {
                    message: format!(
                        "Saved the edited copy ({} × {}) to {}",
                        done.size.0,
                        done.size.1,
                        done.path.display()
                    ),
                },
                Err(e) => TaskDone::Aborted {
                    message: format!("Could not export the edited copy: {e}"),
                },
            }
        });
    }
}

/// Pixel size of the stage picture shown with `shown` applied, when it is already decoded (the
/// viewer asked for it to be): never decodes on the UI thread.
fn stage_pixels_size(
    state: &DesktopState,
    item: &ItemSummary,
    shown: ItemEdit,
) -> Option<(u32, u32)> {
    let path = state.viewer_original_path(item.id)?;
    assets::load_edited_pixels_cached(&path, shown).map(|p| p.size())
}

// ── Pixels everywhere ──────────────────────────────────────────────────────────────────────

/// The edited thumbnail of `id` for the grid, inspector and filmstrip: `None` when the item has
/// no edit (the caller draws its normal thumbnail), `Some(pixels)` — possibly still `None` while
/// it decodes off the UI thread — when it has. Edited tiles never mix with the plain tile cache
/// or the on-disk tile cache.
pub fn edited_tile(state: &DesktopState, id: ItemId, thumb: &Path) -> Option<Option<Pixels>> {
    let edit = state.item_edits.get(&id).copied()?;
    if edit.is_identity() {
        return None;
    }
    // A crop needs the real picture to stay sharp; rotation and flip are fine on the thumbnail.
    // Finding the original is a database query and disk probes, so in a live library that runs
    // on a worker thread: until it answers, the tile is the crop of the thumbnail.
    let source = if edit.crop.is_some() {
        match state.live_library.clone() {
            Some(lib) => state
                .viewer_edit
                .tile_sources
                .get_or_request(
                    id,
                    move || lib.resolve_original_for_item(id).filter(|p| p.is_file()),
                    state.waker.clone(),
                )
                .unwrap_or_else(|| thumb.to_path_buf()),
            None => state
                .viewer_original_path(id)
                .unwrap_or_else(|| thumb.to_path_buf()),
        }
    } else {
        thumb.to_path_buf()
    };
    if state.live_library.is_some() {
        // Resolving the original only starts a sharper decode. Keep the
        // cropped thumbnail until its replacement pixels are actually ready.
        let pixels = assets::load_edited_tile_async(&source, edit, state.waker.clone());
        Some(if pixels.is_none() && source != thumb {
            assets::load_edited_tile_async(thumb, edit, state.waker.clone())
        } else {
            pixels
        })
    } else {
        Some(assets::load_edited_tile(&source, edit))
    }
}

// ── Keys ───────────────────────────────────────────────────────────────────────────────────

/// What an editing key did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyOutcome {
    Handled,
    /// The note key: the caller focuses the note field (that needs a [`Tx`]).
    Annotate,
    Ignored,
}

/// Editing keys of the viewer (lightbox and detached window), checked before the other viewer
/// shortcuts. While a crop is open it owns Enter, Escape and the arrow keys.
pub fn handle_key(state: &mut DesktopState, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if focus_is_text_field(tx.focused()) {
        return false;
    }
    match key_core(state, event) {
        KeyOutcome::Handled => true,
        KeyOutcome::Annotate => {
            state.open_annotation(tx);
            true
        }
        KeyOutcome::Ignored => false,
    }
}

pub(super) fn key_core(state: &mut DesktopState, event: &rune::KeyEvent) -> KeyOutcome {
    use crate::state::ShortcutAction as SA;
    if state.active_crop().is_some() {
        let step = if event.mods.shift { 10.0 } else { 1.0 };
        let resize = event.mods.ctrl || event.mods.cmd;
        match &event.key {
            rune::Key::Enter => {
                state.crop_apply();
            }
            rune::Key::Escape => state.crop_cancel(),
            rune::Key::Left => state.crop_arrow(-step, 0.0, resize),
            rune::Key::Right => state.crop_arrow(step, 0.0, resize),
            rune::Key::Up => state.crop_arrow(0.0, -step, resize),
            rune::Key::Down => state.crop_arrow(0.0, step, resize),
            _ if state.matches_shortcut(SA::CropImage, event) => state.crop_cancel(),
            // Everything else is ignored while cropping so a stray key cannot rotate the
            // picture or step to another item under the box.
            _ => {}
        }
        return KeyOutcome::Handled;
    }
    if state.viewer_edit.menu.is_some() && matches!(&event.key, rune::Key::Escape) {
        state.viewer_edit.menu = None;
        return KeyOutcome::Handled;
    }
    if matches!(&event.key, rune::Key::Escape) && state.cancel_comment_drawing() {
        return KeyOutcome::Handled;
    }
    if state.viewer_edit.eyedropper && matches!(&event.key, rune::Key::Escape) {
        state.exit_eyedropper();
        return KeyOutcome::Handled;
    }
    if state.edit_target().is_none() {
        return KeyOutcome::Ignored;
    }
    if state.matches_shortcut(SA::RotateImage, event) {
        state.edit_rotate_cw();
    } else if state.matches_shortcut(SA::RotateImageLeft, event) {
        state.edit_rotate_ccw();
    } else if state.matches_shortcut(SA::FlipHorizontal, event) {
        state.edit_flip_horizontal();
    } else if state.matches_shortcut(SA::FlipVertical, event) {
        state.edit_flip_vertical();
    } else if state.matches_shortcut(SA::CropImage, event) {
        state.begin_crop();
    } else if state.matches_shortcut(SA::ResetImageEdits, event) {
        state.edit_reset();
    } else if state.matches_shortcut(SA::AnnotateImage, event) {
        return KeyOutcome::Annotate;
    } else if state.matches_shortcut(SA::PickColor, event) {
        state.toggle_eyedropper();
    } else if state.matches_shortcut(SA::CycleStageBackground, event) {
        state.cycle_stage_background();
    } else if state.matches_shortcut(SA::ToggleGrayscale, event) {
        state.toggle_viewer_grayscale();
    } else {
        return KeyOutcome::Ignored;
    }
    KeyOutcome::Handled
}

// ── Stage background, colour picker ────────────────────────────────────────────────────────

/// Effective stage background mode, combining in-viewer overrides and the persisted preview
/// preference so switching from either the Viewer or Settings updates the stage immediately.
pub(super) fn effective_stage_mode(state: &DesktopState) -> StageBackground {
    if state.viewer_edit.background != StageBackground::Dark {
        state.viewer_edit.background
    } else {
        StageBackground::from_viewer_bg(state.prefs.preview.background)
    }
}

/// Whether the viewer stage is currently showing the transparency checkerboard.
pub(super) fn is_checker_background(state: &DesktopState) -> bool {
    effective_stage_mode(state) == StageBackground::Checker
}

/// The solid backdrop colour for the outer viewer canvas (`viewer` / `viewer-pane`).
pub(super) fn canvas_fill(state: &DesktopState) -> Color {
    let (r, g, b) = match effective_stage_mode(state) {
        StageBackground::Dark => state.prefs.preview.background.rgb(),
        StageBackground::Gray => (128, 128, 128),
        StageBackground::Light => (244, 244, 246),
        StageBackground::Checker => (175, 175, 175),
    };
    rgba(r, g, b, 1.0)
}

/// Subtle contrasting border around the viewer media frame on light vs dark backdrops.
pub(super) fn media_border(state: &DesktopState) -> Color {
    if effective_stage_mode(state) == StageBackground::Light {
        rgba(0, 0, 0, 0.14)
    } else {
        rgba(255, 255, 255, 0.10)
    }
}

/// The solid colour behind the picture for the current background setting.
pub(super) fn stage_fill(state: &DesktopState, colors: &ViewerColors) -> Color {
    match effective_stage_mode(state) {
        StageBackground::Dark | StageBackground::Checker => colors.cell,
        StageBackground::Gray => rgba(128, 128, 128, 1.0),
        StageBackground::Light => rgba(244, 244, 246, 1.0),
    }
}

/// Total byte budget for cached Rec.709 grayscale pixel buffers (128 MiB).
/// Holds two 16 MP (64 MiB) stills simultaneously for 2-up compare mode, or >100 animated
/// GIF/WebP frames without LRU thrashing.
pub const GRAYSCALE_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
/// Per-entry byte cap (64 MiB = 16 MP). Stills larger than 16 MP are area-downscaled in a
/// single pass during off-thread Rec.709 conversion so they stay >4K sharp, always fit in
/// the LRU cache, and never OOM or re-convert every frame.
pub const GRAYSCALE_MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of cached entries (generous so multi-frame animations fit inside the byte
/// budget without evicting active loop frames).
pub const GRAYSCALE_CACHE_MAX_ENTRIES: usize = 256;
/// Bounded queue depth for pending off-thread grayscale jobs (enough for 2-up compare +
/// next-frame animation prefetch while shedding stale backlog during rapid scrubbing).
const GRAYSCALE_PENDING_QUEUE_CAP: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct GrayscaleKey {
    ptr: usize,
    w: u32,
    h: u32,
    /// Zero-allocation FNV-1a hash of the `Pixels` handle identity (`Debug` encodes the
    /// handle's monotonic id + generation), preventing ABA collisions on recycled addresses
    /// without pinning full-res source `Pixels` buffers inside the grayscale cache.
    identity_hash: u64,
    /// Fast O(1) distributed content fingerprint across head, tail, and 64 strided samples.
    sample_hash: u64,
}

struct Fnv64(u64);

impl Fnv64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    fn new() -> Self {
        Self(Self::OFFSET)
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }
}

impl std::fmt::Write for Fnv64 {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.write_bytes(s.as_bytes());
        Ok(())
    }
}

fn fingerprint_rgba(data: &[u8]) -> u64 {
    let mut h = Fnv64::new();
    h.write_bytes(&(data.len() as u64).to_le_bytes());
    let head_len = data.len().min(64);
    h.write_bytes(&data[..head_len]);
    if data.len() > 64 {
        let tail_start = data.len().saturating_sub(64);
        h.write_bytes(&data[tail_start..]);
        let step = (data.len() / 64).max(1);
        for i in 0..64 {
            let off = (i * step).min(data.len().saturating_sub(8));
            let end = (off + 8).min(data.len());
            h.write_bytes(&data[off..end]);
        }
    }
    h.0
}

impl GrayscaleKey {
    pub(crate) fn from_pixels(pixels: &Pixels) -> Option<Self> {
        let mut id_hash = Fnv64::new();
        let _ = write!(&mut id_hash, "{pixels:?}");
        let identity_hash = id_hash.0;
        pixels.with_rgba(|w, h, data| {
            (w > 0 && h > 0 && !data.is_empty()).then(|| Self {
                ptr: data.as_ptr() as usize,
                w,
                h,
                identity_hash,
                sample_hash: fingerprint_rgba(data),
            })
        })?
    }
}

struct GrayscaleEntry {
    bytes: usize,
    stamp: u64,
    gray: Pixels,
}

/// Byte-bounded O(log N) LRU cache of Rec.709 grayscale `Pixels` buffers.
pub(crate) struct GrayscaleLru {
    entries: HashMap<GrayscaleKey, GrayscaleEntry>,
    order: BTreeMap<u64, GrayscaleKey>,
    clock: u64,
    total_bytes: usize,
    max_bytes: usize,
    max_entry_bytes: usize,
    max_entries: usize,
}

impl GrayscaleLru {
    pub(crate) fn new(max_bytes: usize, max_entry_bytes: usize, max_entries: usize) -> Self {
        let max_bytes = max_bytes.max(4);
        let max_entry_bytes = max_entry_bytes.clamp(4, max_bytes);
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
            total_bytes: 0,
            max_bytes,
            max_entry_bytes,
            max_entries: max_entries.max(1),
        }
    }

    pub(crate) fn get(&mut self, key: GrayscaleKey) -> Option<Pixels> {
        let entry = self.entries.get_mut(&key)?;
        self.order.remove(&entry.stamp);
        self.clock = self.clock.wrapping_add(1);
        entry.stamp = self.clock;
        self.order.insert(entry.stamp, key);
        Some(entry.gray.clone())
    }

    pub(crate) fn insert(&mut self, key: GrayscaleKey, gray: Pixels, bytes: usize) {
        if bytes == 0 || bytes > self.max_entry_bytes || bytes > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.order.remove(&old.stamp);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(bytes) > self.max_bytes
        {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.order.insert(stamp, key);
        self.entries
            .insert(key, GrayscaleEntry { bytes, stamp, gray });
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.total_bytes)
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, key: GrayscaleKey) -> bool {
        self.entries.contains_key(&key)
    }
}

impl Default for GrayscaleLru {
    fn default() -> Self {
        Self::new(
            GRAYSCALE_CACHE_MAX_BYTES,
            GRAYSCALE_MAX_ENTRY_BYTES,
            GRAYSCALE_CACHE_MAX_ENTRIES,
        )
    }
}

/// ITU-R BT.709 luminance (`0.2126 R + 0.7152 G + 0.0722 B`) in 8-bit fixed-point with
/// exact endpoints (`(0,0,0) -> 0`, `(255,255,255) -> 255`).
#[inline]
pub(crate) fn rec709_luma(r: u8, g: u8, b: u8) -> u8 {
    ((u32::from(r) * 54 + u32::from(g) * 183 + u32::from(b) * 19 + 128) >> 8) as u8
}

/// Computes output dimensions for a grayscale buffer that fits within `max_entry_bytes`,
/// keeping `(w, h)` exact for images within budget (`<= 16 MP` by default) and preserving
/// aspect ratio for larger stills.
pub(crate) fn grayscale_target_dims(w: u32, h: u32, max_entry_bytes: usize) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let max_pixels = (max_entry_bytes / 4).max(1);
    let src_pixels = (w as usize).saturating_mul(h as usize);
    if src_pixels <= max_pixels {
        return (w, h);
    }
    let scale = (max_pixels as f64 / src_pixels as f64).sqrt();
    let max_dim = max_pixels.min(u32::MAX as usize) as u32;
    let mut dw = ((w as f64 * scale).floor() as u32).clamp(1, max_dim);
    let mut dh = ((h as f64 * scale).floor() as u32).clamp(1, max_dim);
    if (dw as usize).saturating_mul(dh as usize) > max_pixels {
        if dw >= dh {
            dw = (max_pixels / dh as usize).max(1) as u32;
        } else {
            dh = (max_pixels / dw as usize).max(1) as u32;
        }
    }
    (dw, dh)
}

/// Converts `pixels` to Rec.709 grayscale (preserving alpha), downscaling >16 MP stills in a
/// single area-averaged pass so output never exceeds `max_entry_bytes`. Periodically polls
/// `cancelled` so stale background jobs abort promptly.
pub(crate) fn convert_pixels_rec709(
    pixels: &Pixels,
    max_entry_bytes: usize,
    cancelled: impl Fn() -> bool,
) -> Option<(Pixels, usize)> {
    pixels
        .with_rgba(|w, h, data| {
            let (dw, dh) = grayscale_target_dims(w, h, max_entry_bytes);
            if dw == 0 || dh == 0 {
                return None;
            }
            let out_bytes = (dw as usize).checked_mul(dh as usize)?.checked_mul(4)?;
            let mut out = vec![0u8; out_bytes];

            if dw == w && dh == h {
                let row_bytes = (w as usize) * 4;
                for y in 0..h as usize {
                    if (y & 63) == 0 && cancelled() {
                        return None;
                    }
                    let row_start = y * row_bytes;
                    let src_row = &data[row_start..row_start + row_bytes];
                    let dst_row = &mut out[row_start..row_start + row_bytes];
                    for (src, dst) in src_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(dst_row.as_chunks_mut::<4>().0)
                    {
                        let lum = rec709_luma(src[0], src[1], src[2]);
                        *dst = [lum, lum, lum, src[3]];
                    }
                }
            } else {
                // Single-pass box/area downscale + Rec.709 conversion: avoids allocating an
                // intermediate full-size RGBA buffer for >16 MP / 8K stills.
                let sw = w as usize;
                let sh = h as usize;
                let d_w = dw as usize;
                let d_h = dh as usize;
                for dy in 0..d_h {
                    if (dy & 31) == 0 && cancelled() {
                        return None;
                    }
                    let y0 = (dy * sh) / d_h;
                    let y1 = (((dy + 1) * sh) / d_h).max(y0 + 1).min(sh);
                    let dst_row = &mut out[dy * d_w * 4..(dy + 1) * d_w * 4];
                    for (dx, dst) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let x0 = (dx * sw) / d_w;
                        let x1 = (((dx + 1) * sw) / d_w).max(x0 + 1).min(sw);
                        let mut sum_r = 0u64;
                        let mut sum_g = 0u64;
                        let mut sum_b = 0u64;
                        let mut sum_a = 0u64;
                        let mut count = 0u64;
                        for sy in y0..y1 {
                            let row_off = sy * sw * 4;
                            for sx in x0..x1 {
                                let off = row_off + sx * 4;
                                sum_r += u64::from(data[off]);
                                sum_g += u64::from(data[off + 1]);
                                sum_b += u64::from(data[off + 2]);
                                sum_a += u64::from(data[off + 3]);
                                count += 1;
                            }
                        }
                        let half = count / 2;
                        let r = ((sum_r + half) / count) as u8;
                        let g = ((sum_g + half) / count) as u8;
                        let b = ((sum_b + half) / count) as u8;
                        let a = ((sum_a + half) / count) as u8;
                        let lum = rec709_luma(r, g, b);
                        *dst = [lum, lum, lum, a];
                    }
                }
            }
            if cancelled() {
                return None;
            }
            Some((Pixels::from_rgba(dw, dh, out), out_bytes))
        })
        .flatten()
}

type GrayscaleWaker = Arc<dyn Fn() + Send + Sync>;

struct GrayscaleJob {
    key: GrayscaleKey,
    pixels: Pixels,
    cache_gen: u64,
    work_gen: u64,
    waker: Option<GrayscaleWaker>,
}

struct GrayscaleWorkerState {
    cache: GrayscaleLru,
    pending: VecDeque<GrayscaleJob>,
    /// Tracks queued or executing keys by `(cache_gen, work_gen)` so rapid slide changes or
    /// grayscale toggles never drop a fresh job's tracking entry.
    in_flight: HashMap<GrayscaleKey, (u64, u64)>,
    active_items: (Option<ItemId>, Option<ItemId>),
    worker_started: bool,
    shutdown: bool,
}

struct GrayscaleShared {
    state: Mutex<GrayscaleWorkerState>,
    condvar: Condvar,
    /// Bumped on cache clear (grayscale off, viewer close, library switch, lock). Any in-flight
    /// job with an older `cache_gen` is dropped without inserting into the cache.
    cache_gen: AtomicU64,
    /// Bumped when navigating slides (active item pair changes). Any in-flight job with an
    /// older `work_gen` is cancelled and dropped so stale slides never overwrite the active one.
    work_gen: AtomicU64,
    /// Monotonically bumped right before invoking `waker()` whenever a background conversion
    /// lands in the cache, so Rune's `on_poll` / `detached_viewer_poll` return `true` and
    /// trigger a real view rebuild.
    completion_epoch: AtomicU64,
    /// Lock-free hint indicating whether the cache or pending/in-flight queues hold work, so
    /// periodic viewer-closed cleanup is a single relaxed load when idle.
    active: AtomicBool,
    #[cfg(test)]
    dropped_stale: AtomicU64,
    /// A test holds this to keep a converted frame from being published until it has navigated.
    #[cfg(test)]
    publish_gate: Mutex<()>,
    /// Jobs the worker finished converting, or gave up on, and brought to the gate.
    #[cfg(test)]
    at_publish_gate: AtomicU64,
}

#[derive(Clone)]
pub(crate) enum GrayscaleOutcome {
    Ready(Pixels),
    Pending,
}

/// Off-UI-thread Rec.709 grayscale conversion pipeline with generation-guarded cancellation
/// and a byte-bounded LRU cache.
pub(crate) struct GrayscalePipeline {
    shared: Arc<GrayscaleShared>,
}

impl GrayscalePipeline {
    pub(crate) fn with_limits(
        max_bytes: usize,
        max_entry_bytes: usize,
        max_entries: usize,
    ) -> Self {
        Self {
            shared: Arc::new(GrayscaleShared {
                state: Mutex::new(GrayscaleWorkerState {
                    cache: GrayscaleLru::new(max_bytes, max_entry_bytes, max_entries),
                    pending: VecDeque::new(),
                    in_flight: HashMap::new(),
                    active_items: (None, None),
                    worker_started: false,
                    shutdown: false,
                }),
                condvar: Condvar::new(),
                cache_gen: AtomicU64::new(1),
                work_gen: AtomicU64::new(1),
                completion_epoch: AtomicU64::new(0),
                active: AtomicBool::new(false),
                #[cfg(test)]
                dropped_stale: AtomicU64::new(0),
                #[cfg(test)]
                publish_gate: Mutex::new(()),
                #[cfg(test)]
                at_publish_gate: AtomicU64::new(0),
            }),
        }
    }

    fn ensure_worker_started(&self, state: &mut GrayscaleWorkerState) {
        if state.worker_started {
            return;
        }
        let shared = Arc::clone(&self.shared);
        if std::thread::Builder::new()
            .name("suzaku-grayscale".into())
            .spawn(move || Self::worker_loop(shared))
            .is_ok()
        {
            state.worker_started = true;
        }
    }

    fn worker_loop(shared: Arc<GrayscaleShared>) {
        loop {
            let (job, max_entry_bytes) = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                while state.pending.is_empty() && !state.shutdown {
                    state = shared
                        .condvar
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if state.shutdown {
                    return;
                }
                // LIFO priority: active frame requests are pushed to the back; animation
                // next-frame prefetches are pushed to the front so they never delay the
                // currently visible frame.
                let Some(job) = state.pending.pop_back() else {
                    continue;
                };
                (job, state.cache.max_entry_bytes)
            };

            let is_stale = || {
                shared.cache_gen.load(Ordering::Acquire) != job.cache_gen
                    || shared.work_gen.load(Ordering::Acquire) != job.work_gen
            };

            let converted = if is_stale() {
                None
            } else {
                convert_pixels_rec709(&job.pixels, max_entry_bytes, is_stale)
            };

            #[cfg(test)]
            {
                shared.at_publish_gate.fetch_add(1, Ordering::Release);
                drop(shared.publish_gate.lock());
            }

            let wake = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.in_flight.get(&job.key) == Some(&(job.cache_gen, job.work_gen)) {
                    state.in_flight.remove(&job.key);
                }
                if let Some((gray, bytes)) = converted
                    && !is_stale()
                {
                    state.cache.insert(job.key, gray, bytes);
                    shared.active.store(true, Ordering::Release);
                    shared.completion_epoch.fetch_add(1, Ordering::Release);
                    job.waker
                } else {
                    #[cfg(test)]
                    shared.dropped_stale.fetch_add(1, Ordering::Relaxed);
                    None
                }
            };
            if let Some(waker) = wake {
                waker();
            }
        }
    }

    /// Tracks the currently visible viewer item(s). When the active slide changes, bumps
    /// `work_gen` and drops queued jobs for the previous slide so stale conversions never
    /// compete with or overwrite the active slide.
    pub(crate) fn note_active_items(&self, primary: Option<ItemId>, compare: Option<ItemId>) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let next = (primary, compare);
        if state.active_items == next {
            return;
        }
        state.active_items = next;
        self.shared.work_gen.fetch_add(1, Ordering::AcqRel);
        #[cfg(test)]
        self.shared
            .dropped_stale
            .fetch_add(state.pending.len() as u64, Ordering::Relaxed);
        state.pending.clear();
        state.in_flight.clear();
    }

    /// Drops all cached grayscale frames and cancels any queued or in-flight conversions.
    pub(crate) fn clear(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.cache_gen.fetch_add(1, Ordering::AcqRel);
        self.shared.work_gen.fetch_add(1, Ordering::AcqRel);
        state.cache.clear();
        #[cfg(test)]
        self.shared
            .dropped_stale
            .fetch_add(state.pending.len() as u64, Ordering::Relaxed);
        state.pending.clear();
        state.in_flight.clear();
        self.shared.active.store(false, Ordering::Release);
    }

    pub(crate) fn clear_if_active(&self) {
        if self.shared.active.load(Ordering::Acquire) {
            self.clear();
        }
    }

    /// Returns `true` when at least one background grayscale conversion completed since
    /// `last_seen`, advancing `last_seen` so the caller repaints once per batch.
    pub(crate) fn poll_completion_epoch(&self, last_seen: &mut u64) -> bool {
        let cur = self.shared.completion_epoch.load(Ordering::Acquire);
        if cur != *last_seen {
            *last_seen = cur;
            true
        } else {
            false
        }
    }

    /// Non-blocking UI-thread lookup: returns `Ready(gray)` on LRU cache hit, or enqueues
    /// off-thread Rec.709 conversion and returns `Pending` immediately (zero UI stall).
    pub(crate) fn request_async(
        &self,
        pixels: &Pixels,
        waker: Option<GrayscaleWaker>,
        high_priority: bool,
    ) -> GrayscaleOutcome {
        let Some(key) = GrayscaleKey::from_pixels(pixels) else {
            return GrayscaleOutcome::Ready(pixels.clone());
        };
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = state.cache.get(key) {
            return GrayscaleOutcome::Ready(hit);
        }
        let cache_gen = self.shared.cache_gen.load(Ordering::Acquire);
        let work_gen = self.shared.work_gen.load(Ordering::Acquire);
        if state.in_flight.get(&key) == Some(&(cache_gen, work_gen)) {
            return GrayscaleOutcome::Pending;
        }
        self.ensure_worker_started(&mut state);
        if !state.worker_started {
            // Defensive fallback only if the OS refused thread creation.
            let max_entry_bytes = state.cache.max_entry_bytes;
            drop(state);
            if let Some((gray, bytes)) = convert_pixels_rec709(pixels, max_entry_bytes, || false) {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.cache.insert(key, gray.clone(), bytes);
                self.shared.active.store(true, Ordering::Release);
                return GrayscaleOutcome::Ready(gray);
            }
            return GrayscaleOutcome::Ready(pixels.clone());
        }
        while state.pending.len() >= GRAYSCALE_PENDING_QUEUE_CAP {
            if let Some(dropped) = state.pending.pop_front()
                && state.in_flight.get(&dropped.key) == Some(&(dropped.cache_gen, dropped.work_gen))
            {
                state.in_flight.remove(&dropped.key);
            }
        }
        let job = GrayscaleJob {
            key,
            pixels: pixels.clone(),
            cache_gen,
            work_gen,
            waker,
        };
        if high_priority {
            state.pending.push_back(job);
        } else {
            state.pending.push_front(job);
        }
        state.in_flight.insert(key, (cache_gen, work_gen));
        self.shared.active.store(true, Ordering::Release);
        self.shared.condvar.notify_one();
        GrayscaleOutcome::Pending
    }

    /// Synchronous Rec.709 conversion backed by the same byte-bounded LRU cache (used by
    /// direct unit helpers and headless single-frame rendering where no event-loop waker exists).
    pub(crate) fn get_or_convert_sync(&self, pixels: &Pixels) -> Pixels {
        let Some(key) = GrayscaleKey::from_pixels(pixels) else {
            return pixels.clone();
        };
        let max_entry_bytes = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = state.cache.get(key) {
                return hit;
            }
            state.cache.max_entry_bytes
        };
        let Some((gray, bytes)) = convert_pixels_rec709(pixels, max_entry_bytes, || false) else {
            return pixels.clone();
        };
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.cache.insert(key, gray.clone(), bytes);
        self.shared.active.store(true, Ordering::Release);
        gray
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cache
            .stats()
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, key: GrayscaleKey) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cache
            .contains(key)
    }

    #[cfg(test)]
    pub(crate) fn dropped_stale_count(&self) -> u64 {
        self.shared.dropped_stale.load(Ordering::Relaxed)
    }

    /// Requests `pixels` and returns once the worker has converted them and waits at
    /// `publish_gate`, which the caller must hold.
    #[cfg(test)]
    fn request_up_to_the_gate(&self, pixels: &Pixels) {
        let before = self.shared.at_publish_gate.load(Ordering::Acquire);
        let _ = self.request_async(pixels, None, true);
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.shared.at_publish_gate.load(Ordering::Acquire) == before {
            assert!(Instant::now() < deadline, "the worker never took the job");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Default for GrayscalePipeline {
    fn default() -> Self {
        Self::with_limits(
            GRAYSCALE_CACHE_MAX_BYTES,
            GRAYSCALE_MAX_ENTRY_BYTES,
            GRAYSCALE_CACHE_MAX_ENTRIES,
        )
    }
}

impl Drop for GrayscalePipeline {
    fn drop(&mut self) {
        self.shared.cache_gen.fetch_add(1, Ordering::AcqRel);
        self.shared.work_gen.fetch_add(1, Ordering::AcqRel);
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        state.pending.clear();
        state.in_flight.clear();
        self.shared.condvar.notify_all();
    }
}

fn with_grayscale_pipeline<R>(f: impl FnOnce(&GrayscalePipeline) -> R) -> R {
    #[cfg(test)]
    {
        thread_local! {
            static TEST_PIPELINE: GrayscalePipeline = GrayscalePipeline::default();
        }
        TEST_PIPELINE.with(f)
    }
    #[cfg(not(test))]
    {
        static PIPELINE: OnceLock<GrayscalePipeline> = OnceLock::new();
        f(PIPELINE.get_or_init(GrayscalePipeline::default))
    }
}

thread_local! {
    static CHECKERS: RefCell<HashMap<(u32, u32), Pixels>> = RefCell::new(HashMap::new());
}

/// Updates the active slide generation for off-thread grayscale conversion so navigating
/// slides promptly cancels any in-flight conversion for the previous item.
pub(crate) fn note_grayscale_active_items(primary: Option<ItemId>, compare: Option<ItemId>) {
    with_grayscale_pipeline(|p| p.note_active_items(primary, compare));
}

/// Drops all cached grayscale pixel buffers and cancels any in-flight background conversions
/// (called when grayscale view is turned off, all viewers close, lock engages, or libraries switch).
pub fn clear_grayscale_cache() {
    with_grayscale_pipeline(GrayscalePipeline::clear);
}

/// Lock-free fast-path clear for periodic poll checks when no viewer is open.
pub(crate) fn clear_grayscale_cache_if_active() {
    with_grayscale_pipeline(GrayscalePipeline::clear_if_active);
}

/// Returns `true` when at least one background grayscale conversion completed since
/// `last_seen`, prompting Rune's poll hook to trigger a view rebuild.
pub fn poll_grayscale_epoch(last_seen: &mut u64) -> bool {
    with_grayscale_pipeline(|p| p.poll_completion_epoch(last_seen))
}

#[cfg(test)]
pub(crate) fn grayscale_cache_stats() -> (usize, usize) {
    with_grayscale_pipeline(GrayscalePipeline::stats)
}

#[cfg(test)]
pub(crate) fn global_grayscale_test_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(test)]
pub(crate) fn enqueue_grayscale_async_for_test(pixels: &Pixels) {
    with_grayscale_pipeline(|p| {
        let _ = p.request_async(pixels, None, true);
    });
}

/// Converts an RGBA8 `Pixels` buffer to Rec.709 luminance grayscale, preserving alpha,
/// respecting the scalable byte-bounded LRU cache policy (>16 MP stills are proportionally
/// downscaled so they always fit cleanly in cache).
pub fn to_grayscale_pixels(pixels: &Pixels) -> Pixels {
    with_grayscale_pipeline(|p| p.get_or_convert_sync(pixels))
}

/// Applies viewer-only display filters (non-destructive Rec.709 grayscale) to `pixels`
/// without stalling the UI thread.
///
/// In live interactive sessions (`state.waker.is_some()`), cache misses schedule conversion
/// on the background `"suzaku-grayscale"` worker thread and return `(pixels.clone(), true)`
/// immediately so the current frame renders smoothly without blocking; once conversion
/// finishes, the waker repaints the viewer with the cached grayscale frame.
pub(super) fn display_pixels_with_status(state: &DesktopState, pixels: &Pixels) -> (Pixels, bool) {
    if !state.viewer_edit.grayscale {
        return (pixels.clone(), false);
    }
    note_grayscale_active_items(state.selected_item, state.viewer_compare_item);
    if let Some(wake) = state.waker.clone() {
        let cb: GrayscaleWaker = Arc::new(move || wake());
        match with_grayscale_pipeline(|p| p.request_async(pixels, Some(cb), true)) {
            GrayscaleOutcome::Ready(gray) => (gray, false),
            GrayscaleOutcome::Pending => (pixels.clone(), true),
        }
    } else {
        (to_grayscale_pixels(pixels), false)
    }
}

/// Applies viewer-only display filters (currently non-destructive grayscale) to `pixels`.
pub(super) fn display_pixels(state: &DesktopState, pixels: &Pixels) -> Pixels {
    display_pixels_with_status(state, pixels).0
}

/// Low-priority background prefetch for upcoming animated frames while grayscale is active,
/// preventing frame-step flicker on looping GIF/WebP/APNG playback.
pub(super) fn prefetch_grayscale_frame(state: &DesktopState, pixels: &Pixels) {
    if !state.viewer_edit.grayscale {
        return;
    }
    let Some(wake) = state.waker.clone() else {
        return;
    };
    note_grayscale_active_items(state.selected_item, state.viewer_compare_item);
    let cb: GrayscaleWaker = Arc::new(move || wake());
    with_grayscale_pipeline(|p| {
        let _ = p.request_async(pixels, Some(cb), false);
    });
}

/// A one-texel-per-square checkerboard of `cols × rows`, scaled up without smoothing so the
/// squares stay crisp at any stage size.
fn checker_pixels(cols: u32, rows: u32) -> Pixels {
    let (cols, rows) = (cols.clamp(2, 512), rows.clamp(2, 512));
    CHECKERS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 12 {
            cache.clear();
        }
        cache
            .entry((cols, rows))
            .or_insert_with(|| {
                let mut raw = Vec::with_capacity((cols * rows * 4) as usize);
                for y in 0..rows {
                    for x in 0..cols {
                        let v: u8 = if (x + y) % 2 == 0 { 200 } else { 150 };
                        raw.extend_from_slice(&[v, v, v, 255]);
                    }
                }
                Pixels::from_rgba(cols, rows, raw)
            })
            .clone()
    })
}

/// Full-stage non-interactive checkerboard backdrop pinned behind the media container.
pub(super) fn stage_checker_layer(key: &'static str, size: (f32, f32)) -> El {
    const SQUARE: f32 = 12.0;
    let cols = (size.0.max(SQUARE * 2.0) / SQUARE).ceil() as u32;
    let rows = (size.1.max(SQUARE * 2.0) / SQUARE).ceil() as u32;
    let checker = checker_pixels(cols, rows);
    el().key(key)
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .pixels_fit(&checker, SurfaceFit::Fill)
        .image_filter(rune::ImageFilter::Nearest)
}

/// Applies the stage background to the media box: a solid colour, or a checkerboard under the
/// picture (`photo` moves into its own layer so the checkerboard can sit beneath it).
/// Returns `(media_el, grayscale_pending)` so the caller can show a subtle non-blocking
/// indicator while a large image converts off-thread.
pub(super) fn with_background_status(
    media: El,
    state: &DesktopState,
    colors: &ViewerColors,
    photo: Option<&Pixels>,
    fitted: (f32, f32),
) -> (El, bool) {
    let mut grayscale_pending = false;
    let shown = photo.map(|pixels| {
        let (px, pending) = display_pixels_with_status(state, pixels);
        grayscale_pending = pending;
        px
    });
    if !is_checker_background(state) {
        let media = media.fill(stage_fill(state, colors));
        let out = match shown.as_ref() {
            Some(pixels) => media.pixels_fit(pixels, SurfaceFit::Fit),
            None => media,
        };
        return (out, grayscale_pending);
    }
    const SQUARE: f32 = 12.0;
    let cols = (fitted.0 / SQUARE).ceil() as u32;
    let rows = (fitted.1 / SQUARE).ceil() as u32;
    let checker = checker_pixels(cols, rows);
    let mut media = media
        .pixels_fit(&checker, SurfaceFit::Fill)
        .image_filter(rune::ImageFilter::Nearest);
    if let Some(pixels) = shown.as_ref() {
        media = media.child(
            el().key("viewer-photo-layer")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .pixels_fit(pixels, SurfaceFit::Fit),
        );
    }
    (media, grayscale_pending)
}

/// Applies the stage background to the media box: a solid colour, or a checkerboard under the
/// picture (`photo` moves into its own layer so the checkerboard can sit beneath it).
pub(super) fn with_background(
    media: El,
    state: &DesktopState,
    colors: &ViewerColors,
    photo: Option<&Pixels>,
    fitted: (f32, f32),
) -> El {
    with_background_status(media, state, colors, photo, fitted).0
}

/// The colour of the picture at the fractional position `(fx, fy)` (`0.0..=1.0` of its width
/// and height).
pub fn sample_pixels(pixels: &Pixels, fx: f32, fy: f32) -> Option<[u8; 3]> {
    pixels.with_rgba(|w, h, data| {
        if w == 0 || h == 0 {
            return None;
        }
        let x = ((fx.clamp(0.0, 1.0) * w as f32) as u32).min(w - 1);
        let y = ((fy.clamp(0.0, 1.0) * h as f32) as u32).min(h - 1);
        let at = (y as usize * w as usize + x as usize) * 4;
        let px = data.get(at..at + 4)?;
        // Composite onto white so a transparent pixel does not read as black.
        let a = u32::from(px[3]);
        let mix = |c: u8| ((u32::from(c) * a + 255 * (255 - a)) / 255) as u8;
        Some([mix(px[0]), mix(px[1]), mix(px[2])])
    })?
}

/// Makes a stage click pick the colour under the pointer and copy it as `#RRGGBB`.
pub(super) fn with_eyedropper(media: El, item: ItemId, photo: Option<Pixels>) -> El {
    media.cursor(Cursor::Crosshair).on_drag(
        move |state: &mut DesktopState, drag: &mut Drag, tx: &mut Tx| {
            if drag.w <= 0.0 || drag.h <= 0.0 || matches!(drag.phase, Phase::Up) {
                return;
            }
            let Some(pixels) = photo.as_ref() else {
                return;
            };
            let Some(rgb) = sample_pixels(pixels, drag.x / drag.w, drag.y / drag.h) else {
                return;
            };
            let picked = PickedColor { item, rgb };
            state.viewer_edit.picked = Some(picked);
            if matches!(drag.phase, Phase::Down) {
                let hex = picked.hex();
                tx.copy(hex.clone());
                state.status_toast = Some(format!("Copied {hex}"));
            }
        },
    )
}

// ── Crop stage ─────────────────────────────────────────────────────────────────────────────

/// Handle size, in points, that a press may be off a corner or edge and still grab it.
const GRIP_TOLERANCE: f32 = 14.0;
/// Length of an edge handle bar and of a corner bracket arm.
const EDGE_BAR: f32 = 28.0;
const CORNER_ARM: f32 = 18.0;
const HANDLE_THICKNESS: f32 = 3.0;

/// The media box while a crop is open: the oriented, uncropped picture with the crop box on top.
pub(super) fn crop_media(
    state: &DesktopState,
    colors: &ViewerColors,
    item: &ItemSummary,
) -> Option<El> {
    let session = state
        .viewer_edit
        .crop
        .as_ref()
        .filter(|c| c.item == item.id)?;
    let ratio = session.bounds.0 / session.bounds.1;
    let photo = stage_pixels(state, item);
    let mut media = el()
        .key("viewer-media")
        .aspect_fit(ratio)
        .radius(STAGE_RADIUS)
        .continuous_corners()
        .clip_rounded(STAGE_RADIUS)
        .fill(stage_fill(state, colors))
        .border(1.0, media_border(state))
        .shadow(24.0, 64.0, rgba(0, 0, 0, 0.62))
        .center();
    if let Some(pixels) = photo.as_ref() {
        media = with_background(media, state, colors, Some(pixels), session.bounds);
    } else {
        media = media.child(monogram(item, colors));
    }
    Some(media.child(crop_overlay(session)))
}

/// A shaded-outside crop box with thirds guides and corner / edge handles, plus the drag that
/// moves and resizes it. Sizes come from layout weights, so it fits any stage size.
fn crop_overlay(session: &CropSession) -> El {
    let (x, y, w, h) = session.rect.to_norm(session.bounds);
    let right = (1.0 - x - w).max(0.0);
    let bottom = (1.0 - y - h).max(0.0);
    let shade = rgba(0, 0, 0, 0.58);
    let line = rgba(255, 255, 255, 0.92);
    let guide = rgba(255, 255, 255, 0.30);
    let handle = rgba(255, 255, 255, 1.0);
    let t = HANDLE_THICKNESS;

    let corner = |key: &'static str, label: &'static str, sides: [f32; 4], align: (bool, bool)| {
        // `align` = (right, bottom): which corner of the box the bracket sits in.
        let pin = (
            (!align.0).then_some(0.0),
            (!align.1).then_some(0.0),
            align.0.then_some(0.0),
            align.1.then_some(0.0),
        );
        el().key(key)
            .label(label)
            .pin(pin.0, pin.1, pin.2, pin.3)
            .size(CORNER_ARM, CORNER_ARM)
            .border_sides(sides, handle)
    };
    let bar_h = |key: &'static str, label: &'static str, top: bool| {
        row()
            .pin(
                Some(0.0),
                top.then_some(0.0),
                Some(0.0),
                (!top).then_some(0.0),
            )
            .justify_center()
            .child(
                el().key(key)
                    .label(label)
                    .size(EDGE_BAR, t)
                    .radius(t / 2.0)
                    .fill(handle),
            )
    };
    let bar_v = |key: &'static str, label: &'static str, left: bool| {
        col()
            .pin(
                left.then_some(0.0),
                Some(0.0),
                (!left).then_some(0.0),
                Some(0.0),
            )
            .justify_center()
            .child(
                el().key(key)
                    .label(label)
                    .size(t, EDGE_BAR)
                    .radius(t / 2.0)
                    .fill(handle),
            )
    };

    let third_cols = row()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(el().grow(1.0))
        .child(el().w(1.0).h_full().fill(guide))
        .child(el().grow(1.0))
        .child(el().w(1.0).h_full().fill(guide))
        .child(el().grow(1.0));
    let third_rows = col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(el().grow(1.0))
        .child(el().h(1.0).w_full().fill(guide))
        .child(el().grow(1.0))
        .child(el().h(1.0).w_full().fill(guide))
        .child(el().grow(1.0));

    let crop_box = el()
        .key("crop-box")
        .grow(w)
        .h_full()
        .min_w(0.0)
        .border(1.0, line)
        .child(third_cols)
        .child(third_rows)
        .child(corner(
            "crop-nw",
            "Crop corner, top left",
            [t, 0.0, 0.0, t],
            (false, false),
        ))
        .child(corner(
            "crop-ne",
            "Crop corner, top right",
            [t, t, 0.0, 0.0],
            (true, false),
        ))
        .child(corner(
            "crop-sw",
            "Crop corner, bottom left",
            [0.0, 0.0, t, t],
            (false, true),
        ))
        .child(corner(
            "crop-se",
            "Crop corner, bottom right",
            [0.0, t, t, 0.0],
            (true, true),
        ))
        .child(bar_h("crop-n", "Crop edge, top", true))
        .child(bar_h("crop-s", "Crop edge, bottom", false))
        .child(bar_v("crop-w", "Crop edge, left", true))
        .child(bar_v("crop-e", "Crop edge, right", false));

    col()
        .key("crop-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .cursor(Cursor::Crosshair)
        .on_drag(crop_drag)
        .child(el().w_full().grow(y).fill(shade))
        .child(
            row()
                .w_full()
                .grow(h)
                .child(el().h_full().grow(x).fill(shade))
                .child(crop_box)
                .child(el().h_full().grow(right).fill(shade)),
        )
        .child(el().w_full().grow(bottom).fill(shade))
}

/// Pointer drag on the crop overlay: grabs a handle (or starts a new box), then resizes or moves.
fn crop_drag(state: &mut DesktopState, drag: &mut Drag, tx: &mut Tx) {
    let Some(session) = state.active_crop_mut() else {
        return;
    };
    if drag.w <= 0.0 || drag.h <= 0.0 {
        return;
    }
    let bounds = session.bounds;
    let (sx, sy) = (bounds.0 / drag.w, bounds.1 / drag.h);
    match drag.phase {
        Phase::Down => {
            let press = (drag.start_x * sx, drag.start_y * sy);
            let tol = GRIP_TOLERANCE * sx;
            let before = session.rect;
            session.gesture = Some(match crop_geom::hit_test(&session.rect, press, tol) {
                Some(grip) => CropGesture {
                    grip,
                    start: before,
                    before,
                },
                None => {
                    let fresh = crop_geom::begin_new(press, bounds);
                    session.rect = fresh;
                    CropGesture {
                        grip: Grip::SE,
                        start: fresh,
                        before,
                    }
                }
            });
        }
        Phase::Move => {
            let Some(gesture) = session.gesture else {
                return;
            };
            let mods = tx.mods();
            let ratio = session
                .ratio()
                // Shift locks whatever proportions the box has right now.
                .or_else(|| {
                    (mods.shift && gesture.start.h > 0.0).then(|| gesture.start.w / gesture.start.h)
                });
            session.rect = crop_geom::drag(
                gesture.start,
                gesture.grip,
                (drag.dx * sx, drag.dy * sy),
                bounds,
                ratio,
                mods.alt,
            );
        }
        Phase::Up => {
            if drag.cancelled()
                && let Some(gesture) = session.gesture
            {
                session.rect = gesture.before;
            }
            session.gesture = None;
        }
    }
}

// ── Chrome ─────────────────────────────────────────────────────────────────────────────────

/// A text chip (aspect presets, menu rows).
fn chip(
    key: String,
    label: &'static str,
    active: bool,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    el().key(key)
        .h(24.0)
        .px(9.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .press_scale(0.96)
        .fill(if active {
            theme.accent_fill
        } else {
            rgba(255, 255, 255, 0.07)
        })
        .hover_fill(if active {
            theme.action_hover()
        } else {
            colors.hover
        })
        .child(text(label).font(TYPE_MICRO_CONTROL).color(if active {
            theme.on_accent
        } else {
            theme.glass_text_primary
        }))
        .on_press(on_press)
}

/// `name (chord)` with the chord the person has bound (not the built-in default).
fn tip(state: &DesktopState, name: &str, action: crate::state::ShortcutAction) -> String {
    format!("{name} ({})", state.shortcut_for(action).display_label())
}

/// The top-bar editing tools for the active image: note, grayscale, transform and the more menu.
pub(super) fn tool_buttons(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    active: Option<&ItemSummary>,
    compact: bool,
) -> El {
    let edit = active
        .map(|item| state.item_edit(item.id))
        .unwrap_or_default();
    use crate::state::ShortcutAction as SA;
    let cropping = state.active_crop().is_some();
    let menu_open = state.viewer_edit.menu == Some(EditMenu::Tools);
    let expanded = state.viewer_edit.menu == Some(EditMenu::Transform);
    let marked = expanded || cropping || !edit.is_identity();
    row()
        .key("viewer-edit-tools")
        .gap(4.0)
        .center_y()
        .child(command_button(
            "viewer-annotate",
            tip(state, "Add a note", SA::AnnotateImage),
            &NOTE,
            theme,
            colors,
            |state: &mut DesktopState, tx: &mut Tx| state.open_annotation(tx),
        ))
        .child(action_control(
            "viewer-grayscale",
            tip(state, "Grayscale", SA::ToggleGrayscale),
            &GRAYSCALE,
            state.viewer_edit.grayscale,
            None,
            theme,
            colors,
            |state: &mut DesktopState, _tx: &mut Tx| state.toggle_viewer_grayscale(),
        ))
        .children(
            active
                .filter(|item| {
                    state
                        .comment_region_target()
                        .is_some_and(|t| t.id == item.id)
                })
                .map(|_| {
                    action_control(
                        "viewer-comment-region",
                        "Comment on a region (drag a box on the picture)",
                        &assets::PIN,
                        state.comments.drawing,
                        None,
                        theme,
                        colors,
                        |state: &mut DesktopState, _tx: &mut Tx| state.toggle_comment_drawing(),
                    )
                }),
        )
        .child(
            row()
                .key("viewer-transform")
                .h(ACTION_BUTTON)
                .px(8.0)
                .gap(6.0)
                .center_y()
                .radius(ACTION_RADIUS)
                .continuous_corners()
                .role("button")
                .label("Transform")
                .help("Rotate, flip or crop")
                .focusable(true)
                .focus_ring(2.0, 1.0, theme.selection)
                .fill(if marked {
                    theme.accent.alpha(0.18)
                } else {
                    theme.ctl
                })
                .hover_fill(colors.hover)
                .border(
                    1.0,
                    if marked {
                        theme.accent.alpha(0.42)
                    } else {
                        colors.hair
                    },
                )
                .child(icon(&TRANSFORM, ACTION_ICON).color(theme.glass_text_primary))
                .children((!compact).then(|| {
                    text("Transform")
                        .font(ui::TYPE_META_MEDIUM)
                        .color(theme.glass_text_primary)
                }))
                .child(icon(&assets::CARET_DOWN, 10.0).color(theme.glass_text_secondary))
                .on_press(move |s: &mut DesktopState| {
                    s.viewer_edit.menu = (!expanded).then_some(EditMenu::Transform);
                }),
        )
        .child(
            el().key("viewer-edit-menu")
                .size(ACTION_BUTTON, ACTION_BUTTON)
                .radius(ACTION_RADIUS)
                .continuous_corners()
                .center()
                .role("button")
                .label("More image tools")
                .help("More image tools")
                .focusable(true)
                .press_scale(0.96)
                .fill(if menu_open {
                    theme.accent.alpha(0.18)
                } else {
                    ACTION_FILL
                })
                .hover_fill(colors.hover)
                .border(
                    1.0,
                    if menu_open {
                        theme.accent.alpha(0.42)
                    } else {
                        ACTION_BORDER
                    },
                )
                .child(icon(&IMAGE_TOOLS, ACTION_ICON).color(if menu_open {
                    theme.accent
                } else {
                    theme.glass_text_secondary
                }))
                .on_press(|state: &mut DesktopState| {
                    state.viewer_edit.menu = if state.viewer_edit.menu == Some(EditMenu::Tools) {
                        None
                    } else {
                        Some(EditMenu::Tools)
                    };
                }),
        )
}

/// One row of a tool menu: label, optional shortcut hint, optional leading glyph.
fn menu_row(
    key: &'static str,
    label: &'static str,
    hint: impl Into<String>,
    glyph: Option<&'static Icon>,
    on: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    let mut r = row()
        .key(key)
        .w_full()
        .h(30.0)
        .px(8.0)
        .gap(ui::GAP_ROW)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center_y()
        .role("button")
        .label(label)
        .focusable(true)
        .press_scale(0.98)
        .hover_fill(theme.hover)
        .fill(if on { theme.selrow } else { Color::TRANSPARENT });
    // Rows without a glyph keep the same text column as rows with one.
    r = match glyph {
        Some(glyph) => r.child(icon(glyph, 15.0).color(theme.glass_text_secondary)),
        None => r.child(el().size(15.0, 15.0)),
    };
    r = r.child(
        text(label)
            .font(TYPE_MICRO_CONTROL)
            .color(theme.glass_text_primary)
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
    );
    let hint: String = hint.into();
    if !hint.is_empty() {
        r = r.child(
            text(hint)
                .font(TYPE_MICRO)
                .color(theme.glass_text_secondary),
        );
    }
    r.on_press(on_press)
}

fn popover_shell(
    key: &'static str,
    anchor: &'static str,
    width: f32,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
) -> El {
    col()
        .key(key)
        .w(width)
        .padding(8.0)
        .gap(2.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(theme.menu_surface())
        .backdrop_blur(24.0)
        .border_gradient(1.0, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.05))
        .shadow(12.0, 32.0, colors.shadow)
        .anchored_fit(anchor, Side::Bottom, Align::End, 6.0)
        .modal(true, |s: &mut DesktopState| s.viewer_edit.menu = None)
        .on_escape(|s: &mut DesktopState, _tx| s.viewer_edit.menu = None)
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
}

fn transform_popover(state: &DesktopState, theme: &PhoenixTheme, colors: &ViewerColors) -> El {
    use crate::state::ShortcutAction as SA;
    let edit = state
        .selected_item
        .map(|id| state.item_edit(id))
        .unwrap_or_default();
    let mut menu = popover_shell(
        "viewer-transform-popover",
        "viewer-transform",
        250.0,
        theme,
        colors,
    );
    for (key, label, shortcut, glyph, on) in [
        (
            "viewer-rotate-left",
            "Rotate left 90°",
            SA::RotateImageLeft,
            &ROTATE_CCW,
            false,
        ),
        (
            "viewer-rotate",
            "Rotate right 90°",
            SA::RotateImage,
            &assets::ROTATE_CW,
            edit.turns != 0,
        ),
        (
            "viewer-flip",
            "Flip horizontally",
            SA::FlipHorizontal,
            &assets::FLIP_H,
            edit.flip_h,
        ),
        (
            "viewer-flip-v",
            "Flip vertically",
            SA::FlipVertical,
            &FLIP_V,
            false,
        ),
    ] {
        menu = menu.child(menu_row(
            key,
            label,
            state.shortcut_for(shortcut).display_label(),
            Some(glyph),
            on,
            theme,
            move |s, _| {
                // Leave the menu in place for a second quarter turn or a flip.
                match shortcut {
                    SA::RotateImageLeft => s.edit_rotate_ccw(),
                    SA::RotateImage => s.edit_rotate_cw(),
                    SA::FlipHorizontal => s.edit_flip_horizontal(),
                    SA::FlipVertical => s.edit_flip_vertical(),
                    _ => unreachable!(),
                };
            },
        ));
    }
    if state.viewer_compare_item.is_none() {
        let cropping = state.active_crop().is_some();
        menu = menu
            .child(el().w_full().h(1.0).my(3.0).fill(colors.hair))
            .child(menu_row(
                "viewer-crop",
                if cropping { "Cancel crop" } else { "Crop" },
                state.shortcut_for(SA::CropImage).display_label(),
                Some(&CROP),
                cropping || edit.crop.is_some(),
                theme,
                |s, _| {
                    s.viewer_edit.menu = None;
                    if s.active_crop().is_some() {
                        s.crop_cancel();
                    } else {
                        s.begin_crop();
                    }
                },
            ));
    }
    menu
}

fn tools_popover(state: &DesktopState, theme: &PhoenixTheme, colors: &ViewerColors) -> El {
    use crate::state::ShortcutAction as SA;
    let animated = state
        .selected_item
        .and_then(|id| state.store.get_by_id(id))
        .is_some_and(super::is_animated_image_item);
    let edited = state
        .selected_item
        .is_some_and(|id| !state.item_edit(id).is_identity());
    let mut menu = popover_shell(
        "viewer-edit-popover",
        "viewer-edit-menu",
        244.0,
        theme,
        colors,
    )
    .child(menu_row(
        "edit-menu-grayscale",
        "Grayscale view",
        state.shortcut_for(SA::ToggleGrayscale).display_label(),
        Some(&GRAYSCALE),
        state.viewer_edit.grayscale,
        theme,
        |s: &mut DesktopState, _tx: &mut Tx| s.toggle_viewer_grayscale(),
    ))
    .child(menu_row(
        "edit-menu-pick-color",
        "Pick a colour from the image",
        state.shortcut_for(SA::PickColor).display_label(),
        Some(&EYEDROPPER),
        state.viewer_edit.eyedropper,
        theme,
        |s: &mut DesktopState, _tx: &mut Tx| s.toggle_eyedropper(),
    ))
    .child(menu_row(
        "edit-menu-background",
        match effective_stage_mode(state) {
            StageBackground::Dark
                if state.prefs.preview.background == crate::prefs_ext::ViewerBackground::Black =>
            {
                "Background: black"
            }
            StageBackground::Dark => "Background: dark",
            StageBackground::Gray => "Background: gray",
            StageBackground::Light => "Background: light",
            StageBackground::Checker => "Background: checkerboard",
        },
        state.shortcut_for(SA::CycleStageBackground).display_label(),
        Some(&BACKGROUND),
        effective_stage_mode(state) != StageBackground::Dark
            || state.prefs.preview.background == crate::prefs_ext::ViewerBackground::Black,
        theme,
        |s: &mut DesktopState, _tx: &mut Tx| s.cycle_stage_background(),
    ))
    .child(menu_row(
        "edit-menu-set-thumbnail",
        "Set custom thumbnail…",
        "",
        None,
        false,
        theme,
        |s: &mut DesktopState, tx: &mut Tx| {
            s.viewer_edit.menu = None;
            if let Some(id) = s.selected_item {
                s.pick_custom_thumbnail(id, tx);
            }
        },
    ))
    .child(menu_row(
        "edit-menu-reset-thumbnail",
        "Reset thumbnail",
        "",
        None,
        false,
        theme,
        |s: &mut DesktopState, _tx: &mut Tx| {
            s.viewer_edit.menu = None;
            if let Some(id) = s.selected_item {
                s.reset_custom_thumbnail(id);
            }
        },
    ));
    if edited {
        menu = menu.child(el().w_full().h(1.0).my(4.0).fill(colors.hair));
        menu = menu.child(menu_row(
            "edit-menu-reset",
            "Reset edits",
            state.shortcut_for(SA::ResetImageEdits).display_label(),
            None,
            false,
            theme,
            |s: &mut DesktopState, _tx: &mut Tx| {
                s.viewer_edit.menu = None;
                s.edit_reset();
            },
        ));
        if !animated {
            menu = menu
                .child(menu_row(
                    "edit-menu-save-new",
                    "Save as new item",
                    "",
                    None,
                    false,
                    theme,
                    |s: &mut DesktopState, _tx: &mut Tx| s.save_edited_as_new_item(),
                ))
                .child(menu_row(
                    "edit-menu-export",
                    "Export edited copy…",
                    "",
                    None,
                    false,
                    theme,
                    |s: &mut DesktopState, tx: &mut Tx| s.export_edited_copy(tx),
                ));
        }
        menu = menu.child(
            text("The original file is never changed.")
                .key("edit-menu-note")
                .font(TYPE_MICRO)
                .color(colors.text_secondary)
                .px(8.0)
                .pt(4.0),
        );
    }
    menu
}

/// Zoom presets as a share of the image's own pixels (the readout's units).
const ZOOM_PRESETS: [u32; 6] = [25, 50, 100, 200, 400, 800];

fn zoom_popover(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    stage: (f32, f32),
    actual: f32,
) -> El {
    let current = zoom_readout_percent(clamp_zoom(state.viewer_zoom), actual);
    let mut menu = popover_shell(
        "viewer-zoom-popover",
        "viewer-zoom-level",
        168.0,
        theme,
        colors,
    )
    .child(menu_row(
        "zoom-preset-fit",
        "Fit to window",
        "",
        None,
        (state.viewer_zoom - zoom_fit()).abs() < ZOOM_MATCH_EPS,
        theme,
        move |s: &mut DesktopState, _tx: &mut Tx| {
            s.viewer_edit.menu = None;
            set_zoom(s, zoom_fit(), stage);
        },
    ));
    for pct in ZOOM_PRESETS {
        let key: &'static str = match pct {
            25 => "zoom-preset-25",
            50 => "zoom-preset-50",
            100 => "zoom-preset-100",
            200 => "zoom-preset-200",
            400 => "zoom-preset-400",
            _ => "zoom-preset-800",
        };
        let label: &'static str = match pct {
            25 => "25%",
            50 => "50%",
            100 => "100% (actual size)",
            200 => "200%",
            400 => "400%",
            _ => "800%",
        };
        menu = menu.child(menu_row(
            key,
            label,
            "",
            None,
            current == pct,
            theme,
            move |s: &mut DesktopState, _tx: &mut Tx| {
                s.viewer_edit.menu = None;
                set_zoom(s, actual * pct as f32 / 100.0, stage);
            },
        ));
    }
    menu
}

/// The floating bar under an open crop: aspect presets, live size, Cancel and Apply.
fn crop_bar(session: &CropSession, theme: &PhoenixTheme, colors: &ViewerColors) -> El {
    let (w, h) = session.pixel_size();
    let mut presets = row().key("crop-aspects").gap(4.0).center_y();
    for preset in AspectPreset::ALL {
        let label = preset.label();
        presets = presets.child(chip(
            format!("crop-aspect-{}", preset.slug()),
            label,
            session.aspect == preset,
            theme,
            colors,
            move |s: &mut DesktopState| s.crop_set_aspect(preset),
        ));
    }
    let hint = "Shift locks the ratio · Alt resizes from the centre · arrows nudge";
    col()
        .key("crop-bar")
        .help(hint)
        .padding(10.0)
        .gap(ui::GAP_ROW)
        .items_center()
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(theme.menu_surface())
        .backdrop_blur(24.0)
        .border_gradient(1.0, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.05))
        .shadow(12.0, 32.0, colors.shadow)
        .child(presets)
        .child(
            row()
                .key("crop-actions")
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .child(
                    text(format!("{w} × {h} px"))
                        .key("crop-size")
                        .font(crate::theme::TYPE_ROW_COUNT)
                        .color(theme.glass_text_primary)
                        .min_w(0.0)
                        // The keyboard shortcuts live in the tooltip: a line of hint text made
                        // the bar far wider than the picture it floats over.
                        .help(hint),
                )
                .child(el().key("crop-hint").grow(1.0).min_w(0.0).h(1.0))
                .child(
                    el().key("crop-cancel")
                        .h(26.0)
                        .px(12.0)
                        .radius(7.0)
                        .continuous_corners()
                        .center()
                        .role("button")
                        .label("Cancel crop")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(rgba(255, 255, 255, 0.08))
                        .hover_fill(colors.hover)
                        .child(
                            text("Cancel")
                                .font(TYPE_CONTROL_MEDIUM)
                                .color(theme.glass_text_primary),
                        )
                        .on_press(|s: &mut DesktopState| s.crop_cancel()),
                )
                .child(
                    el().key("crop-apply")
                        .h(26.0)
                        .px(12.0)
                        .radius(7.0)
                        .continuous_corners()
                        .center()
                        .role("button")
                        .label("Apply crop")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.accent_fill)
                        .child(
                            text("Apply")
                                .font(TYPE_CONTROL_MEDIUM)
                                .color(theme.on_accent),
                        )
                        .on_press(|s: &mut DesktopState| {
                            s.crop_apply();
                        }),
                ),
        )
}

/// The picked-colour chip shown while the colour picker is armed.
fn picker_chip(state: &DesktopState, theme: &PhoenixTheme, colors: &ViewerColors) -> El {
    let picked = state
        .viewer_edit
        .picked
        .filter(|p| Some(p.item) == state.selected_item);
    let mut chip = row()
        .key("picker-chip")
        .h(32.0)
        .px(10.0)
        .gap(ui::GAP_ROW)
        .center_y()
        .radius(16.0)
        .continuous_corners()
        .fill(theme.menu_surface())
        .backdrop_blur(24.0)
        .border(1.0, rgba(255, 255, 255, 0.14))
        .shadow(8.0, 24.0, colors.shadow)
        .on_escape(|s: &mut DesktopState, _tx| {
            if !s.cancel_comment_drawing() {
                s.exit_eyedropper();
            }
        });
    if let Some(p) = picked {
        chip = chip
            .child(
                el().key("picker-swatch")
                    .size(16.0, 16.0)
                    .radius(ui::RADIUS_CONTROL)
                    .fill(rgba(p.rgb[0], p.rgb[1], p.rgb[2], 1.0))
                    .border(1.0, rgba(255, 255, 255, 0.4)),
            )
            .child(
                text(p.hex())
                    .key("picker-hex")
                    .font(TYPE_MICRO_TABULAR)
                    .color(theme.glass_text_primary),
            );
    }
    chip.child(
        text(if picked.is_some() {
            "copied · click for another · Esc to exit"
        } else {
            "Click the picture to copy a colour · Esc to exit"
        })
        .key("picker-hint")
        .font(TYPE_MICRO)
        .color(colors.text_secondary),
    )
    .child(
        el().key("picker-done")
            .size(20.0, 20.0)
            .radius(10.0)
            .center()
            .role("button")
            .label("Stop picking colours")
            .focusable(true)
            .hover_fill(colors.hover)
            .child(icon(&assets::X_MARK, 11.0).color(theme.glass_text_secondary))
            .on_press(|s: &mut DesktopState| s.exit_eyedropper()),
    )
}

/// Overlays the viewer adds to its root: the crop bar, the colour chip and the open tool menu.
#[allow(clippy::too_many_arguments)]
pub(super) fn root_overlays(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    chrome: bool,
    inspector_width: f32,
    stage: (f32, f32),
    active: Option<&ItemSummary>,
    scale: f32,
) -> Vec<El> {
    let mut out = Vec::new();
    let bottom = if chrome {
        FILMSTRIP_HEIGHT + 14.0
    } else {
        14.0
    };
    let place = |bar: El, key: &'static str| {
        row()
            .key(key)
            .pin(
                Some(0.0),
                None,
                Some(inspector_width.max(0.0)),
                Some(bottom),
            )
            .justify_center()
            .child(bar)
    };
    if let Some(session) = state.active_crop() {
        out.push(place(crop_bar(session, theme, colors), "crop-bar-dock"));
    } else if state.viewer_edit.eyedropper && image_tools_apply(active) {
        out.push(place(picker_chip(state, theme, colors), "picker-chip-dock"));
    }
    if chrome {
        match state.viewer_edit.menu {
            Some(EditMenu::Transform) => out.push(transform_popover(state, theme, colors)),
            Some(EditMenu::Tools) => out.push(tools_popover(state, theme, colors)),
            Some(EditMenu::Zoom) => {
                let stage = stage_cell(state, stage);
                let actual = zoom_actual(state, active, stage, scale);
                out.push(zoom_popover(state, theme, colors, stage, actual));
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_backgrounds_cycle_through_all_four() {
        let mut bg = StageBackground::Dark;
        let mut seen = vec![bg];
        for _ in 0..3 {
            bg = bg.next();
            seen.push(bg);
        }
        assert_eq!(
            seen,
            [
                StageBackground::Dark,
                StageBackground::Gray,
                StageBackground::Light,
                StageBackground::Checker
            ]
        );
        assert_eq!(bg.next(), StageBackground::Dark);
    }

    #[test]
    fn sampling_reads_the_pixel_under_the_pointer_and_flattens_alpha() {
        // 2×1: opaque red, then fully transparent black.
        let pixels = Pixels::from_rgba(2, 1, vec![255, 0, 0, 255, 0, 0, 0, 0]);
        assert_eq!(sample_pixels(&pixels, 0.1, 0.5), Some([255, 0, 0]));
        assert_eq!(
            sample_pixels(&pixels, 0.9, 0.5),
            Some([255, 255, 255]),
            "transparent reads as white, not black"
        );
        assert_eq!(
            sample_pixels(&pixels, 5.0, -3.0),
            Some([255, 255, 255]),
            "positions outside the picture clamp to its nearest edge pixel"
        );
    }

    fn temp_png(tag: &str, w: u32, h: u32) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("suzaku-edit-tile-{}-{tag}.png", std::process::id()));
        image::RgbaImage::from_pixel(w, h, image::Rgba([200, 30, 30, 255]))
            .save(&path)
            .expect("png");
        path
    }

    #[test]
    fn edited_tiles_apply_the_edit_and_unedited_items_use_the_normal_thumbnail() {
        let path = temp_png("tile", 20, 10);
        let mut state = DesktopState::default();
        let id = ItemId(7);
        state.item_media_paths.insert(id, (path.clone(), 0));
        assert!(
            edited_tile(&state, id, &path).is_none(),
            "no edit: the caller draws its own thumbnail"
        );
        state.item_edits.insert(
            id,
            ItemEdit {
                turns: 1,
                ..ItemEdit::default()
            },
        );
        let tile = edited_tile(&state, id, &path)
            .expect("edited")
            .expect("decoded synchronously without a live library");
        assert_eq!(tile.size(), (10, 20), "the grid tile is rotated");
        // A crop shows only the chosen region.
        state.item_edits.insert(
            id,
            ItemEdit {
                turns: 0,
                flip_h: false,
                crop: Some(CropRect::from_norm(0.0, 0.0, 0.5, 1.0)),
            },
        );
        let cropped = edited_tile(&state, id, &path)
            .expect("edited")
            .expect("tile");
        assert_eq!(cropped.size(), (10, 10));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn edits_are_saved_to_the_library_undone_and_reloaded() {
        use crate::library::tests::seeded_library;
        let (lib, dir) = seeded_library("viewer-edit-state");
        let lib = std::sync::Arc::new(lib);
        let mut state = DesktopState {
            live_library: Some(lib.clone()),
            ..DesktopState::default()
        };
        let edit = ItemEdit {
            turns: 3,
            flip_h: true,
            crop: Some(CropRect::from_norm(0.1, 0.1, 0.5, 0.5)),
        };
        assert!(state.record_item_edit(ItemId(3), edit, "Rotate"));
        assert_eq!(
            lib.item_edit(ItemId(3)).expect("read edit"),
            Some(edit),
            "written to the database"
        );
        assert_eq!(state.item_edit(ItemId(3)), edit);

        // A fresh state attaching to the same library sees it.
        let mut fresh = DesktopState {
            live_library: Some(lib.clone()),
            ..DesktopState::default()
        };
        fresh.load_item_edits_from_library();
        assert_eq!(fresh.item_edit(ItemId(3)), edit);

        assert!(state.undo_last_edit());
        assert_eq!(
            lib.item_edit(ItemId(3)).expect("read edit"),
            None,
            "undo removes the stored edit"
        );
        assert!(state.item_edits.is_empty());
        assert!(state.redo_last_edit());
        assert_eq!(lib.item_edit(ItemId(3)).expect("read edit"), Some(edit));

        // Read-only mode refuses and stores nothing.
        let mut locked = DesktopState {
            live_library: Some(lib.clone()),
            ..DesktopState::default()
        };
        locked.prefs.read_only_mode = true;
        assert!(!locked.record_item_edit(ItemId(2), edit, "Rotate"));
        assert_eq!(lib.item_edit(ItemId(2)).expect("read edit"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn picked_colour_formats_as_hex() {
        let p = PickedColor {
            item: ItemId(1),
            rgb: [0x1A, 0xB2, 0x03],
        };
        assert_eq!(p.hex(), "#1AB203");
    }

    #[test]
    fn checker_pixels_alternate_and_are_cached() {
        let a = checker_pixels(4, 4);
        assert_eq!(a.size(), (4, 4));
        let first = sample_pixels(&a, 0.0, 0.0).expect("sample");
        let second = sample_pixels(&a, 0.3, 0.0).expect("sample");
        assert_ne!(first, second, "neighbouring squares differ");
        assert_eq!(checker_pixels(4, 4).size(), (4, 4));
    }

    #[test]
    fn only_images_are_editable() {
        let mut item = ItemSummary {
            id: ItemId(1),
            name: "a".into(),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 0,
            width: 10,
            height: 10,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        };
        assert!(is_editable(&item));
        item.kind = MediaKind::AnimatedImage;
        assert!(is_editable(&item));
        item.kind = MediaKind::Video;
        assert!(!is_editable(&item));
        item.kind = MediaKind::Other;
        assert!(!is_editable(&item));
    }

    // ── Regression tests for the review round ──────────────────────────────────────────────

    fn photo(id: u32, w: u32, h: u32) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: format!("photo-{id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 0,
            width: w,
            height: h,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    /// A state with the viewer open on the first of `items` (`id, width, height`).
    fn viewer_state(items: &[(u32, u32, u32)]) -> DesktopState {
        let mut state = DesktopState::default();
        state.set_window_items(items.iter().map(|&(id, w, h)| photo(id, w, h)).collect());
        state.viewer_open = true;
        state.select_single(ItemId(items[0].0));
        state
    }

    #[test]
    fn a_crop_belongs_to_the_item_it_was_opened_on() {
        let mut state = viewer_state(&[(1, 400, 600), (2, 300, 300)]);
        assert!(state.begin_crop());
        assert!(state.active_crop().is_some());
        // Stepping to the next picture (filmstrip, arrows, slideshow all go through selection).
        state.select_single(ItemId(2));
        assert!(
            state.viewer_edit.crop.is_none(),
            "the crop is dropped, not left open invisibly"
        );
        // The tools work on the new picture instead of silently doing nothing.
        assert!(state.edit_rotate_cw());
        assert_eq!(state.item_edit(ItemId(2)).turns, 1);
        assert!(state.item_edit(ItemId(1)).is_identity());
        assert!(state.begin_crop(), "and a crop can be opened on it");
        // Closing the viewer ends the crop too.
        state.close_viewer();
        assert!(state.viewer_edit.crop.is_none());
    }

    #[test]
    fn a_stale_crop_cannot_resurrect_an_undone_edit() {
        // The reviewers' sequence: crop on A, go to B, Ctrl+Z (undoes A's rotate), back to A,
        // Enter. Before the fix, Enter wrote the rotation captured when the crop opened.
        let mut state = viewer_state(&[(1, 400, 600), (2, 300, 300)]);
        assert!(state.edit_rotate_cw());
        assert_eq!(state.item_edit(ItemId(1)).turns, 1);
        assert!(state.begin_crop());
        state.select_single(ItemId(2));
        assert!(state.undo_last_edit(), "undoes A's rotation");
        state.select_single(ItemId(1));
        assert!(!state.crop_apply(), "there is no crop left to apply");
        assert!(
            state.item_edit(ItemId(1)).is_identity(),
            "the undone rotation stays undone"
        );
    }

    #[test]
    fn an_undo_while_the_crop_is_open_cancels_the_crop_instead_of_resurrecting_the_edit() {
        let mut state = viewer_state(&[(1, 400, 600)]);
        assert!(state.edit_rotate_cw());
        assert!(state.begin_crop());
        // Undo from the menu or the app-control API while the box is open on the same item.
        assert!(state.undo_last_edit());
        assert!(state.item_edit(ItemId(1)).is_identity());
        assert!(
            !state.crop_apply(),
            "the box was drawn on the rotated picture"
        );
        assert!(
            state.item_edit(ItemId(1)).is_identity(),
            "the undone rotation is not written back"
        );
        assert!(state.viewer_edit.crop.is_none());
    }

    #[test]
    fn the_crop_readout_is_the_exact_size_the_render_produces() {
        // Odd sizes and a turned picture: the readout must be what the stored edit yields.
        let mut state = viewer_state(&[(1, 401, 603)]);
        assert!(state.edit_rotate_cw());
        assert!(state.begin_crop());
        let session = state.viewer_edit.crop.as_mut().expect("crop");
        session.rect = PxRect::new(13.4, 27.6, 211.3, 187.9);
        let readout = session.pixel_size();
        assert!(state.crop_apply());
        assert_eq!(state.item_edit(ItemId(1)).output_size(401, 603), readout);
    }

    #[test]
    fn an_unreadable_edit_table_blocks_editing_instead_of_looking_like_no_edits() {
        use crate::library::tests::seeded_library;
        let (lib, dir) = seeded_library("edits-unreadable");
        let lib = Arc::new(lib);
        let mut state = DesktopState {
            live_library: Some(lib.clone()),
            ..DesktopState::default()
        };
        state.set_window_items(vec![photo(3, 400, 600)]);
        state.viewer_open = true;
        state.select_single(ItemId(3));
        assert!(state.edit_rotate_cw());
        let stored = lib.item_edit(ItemId(3)).expect("read").expect("an edit");

        // Another connection breaks the table (a locked or corrupt database in real life).
        let other = rusqlite::Connection::open(&lib.db_path).expect("second connection");
        other
            .execute_batch("ALTER TABLE item_edits RENAME TO item_edits_hidden")
            .expect("hide the table");
        state.load_item_edits_from_library();
        assert!(
            state.viewer_edit.edits_error.is_some(),
            "the failed read is remembered, not turned into an empty map"
        );
        // Every edit path refuses: none may build on the (unknown) empty state.
        assert!(!state.edit_rotate_cw());
        assert!(!state.edit_flip_horizontal());
        assert!(!state.begin_crop());
        assert!(!state.edit_reset());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("paused"))
        );

        // The database is readable again: nothing was overwritten meanwhile, and editing resumes
        // on top of the real edit (not on top of "no edits").
        other
            .execute_batch("ALTER TABLE item_edits_hidden RENAME TO item_edits")
            .expect("restore the table");
        assert_eq!(
            lib.item_edit(ItemId(3)).expect("read"),
            Some(stored),
            "the stored edit survived the failed period"
        );
        assert!(
            state.edit_flip_horizontal(),
            "the next attempt re-reads and proceeds"
        );
        assert!(state.viewer_edit.edits_error.is_none());
        let now = state.item_edit(ItemId(3));
        assert_eq!(
            now.turns, stored.turns,
            "the earlier rotation is still there"
        );
        assert!(now.flip_h);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_tile_source_lookup_runs_off_the_calling_thread_and_is_remembered() {
        let sources = TileSources::default();
        let caller = std::thread::current().id();
        let (ran_on, ran) = mpsc::channel();
        let found = sources.get_or_request(
            ItemId(1),
            move || {
                ran_on.send(std::thread::current().id()).expect("send");
                Some(PathBuf::from("/original.png"))
            },
            None,
        );
        assert_eq!(
            found, None,
            "the first answer is a placeholder, never a wait"
        );
        let worker = ran
            .recv_timeout(Duration::from_secs(5))
            .expect("lookup ran");
        assert_ne!(worker, caller, "the lookup did not run on the UI thread");
        let deadline = Instant::now() + Duration::from_secs(5);
        let resolved = loop {
            // A second lookup must not run the (panicking) resolver again.
            let got = sources.get_or_request(ItemId(1), || panic!("asked twice"), None);
            if got.is_some() || Instant::now() > deadline {
                break got;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(resolved, Some(PathBuf::from("/original.png")));
    }

    #[test]
    fn a_library_switch_discards_lookups_still_in_flight() {
        let sources = TileSources::default();
        let (release, gate) = mpsc::channel::<()>();
        let (started_tx, started) = mpsc::channel();
        sources.get_or_request(
            ItemId(5),
            move || {
                started_tx.send(()).expect("send");
                gate.recv_timeout(Duration::from_secs(5)).ok();
                Some(PathBuf::from("/old-library/5.png"))
            },
            None,
        );
        started
            .recv_timeout(Duration::from_secs(5))
            .expect("started");
        sources.clear(); // a different library attached
        release.send(()).expect("release");
        // The old library's answer must never be served for the new library's item 5.
        let new_answer = (|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let got = sources.get_or_request(
                    ItemId(5),
                    || Some(PathBuf::from("/new-library/5.png")),
                    None,
                );
                if got.is_some() || Instant::now() > deadline {
                    return got;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })();
        assert_eq!(new_answer, Some(PathBuf::from("/new-library/5.png")));
    }

    #[test]
    fn a_cropped_grid_tile_shows_the_cropped_thumbnail_until_the_original_is_found() {
        use crate::library::tests::seeded_library;
        let (lib, dir) = seeded_library("edited-tile-source");
        lib.bootstrap().expect("name cache");
        let incoming = dir.join("incoming");
        std::fs::create_dir_all(&incoming).expect("incoming");
        image::RgbaImage::from_pixel(20, 10, image::Rgba([200, 30, 30, 255]))
            .save(incoming.join("orig.png"))
            .expect("original");
        let imported = lib.import_files(
            &[incoming.join("orig.png")],
            Some(phoenix_core::FolderId(3)),
            |_, _| {},
        );
        let id = imported.imported[0];
        // The library's thumbnail is twice the size of the original here, so the two sources
        // give visibly different tiles.
        let thumb = dir.join("thumb.png");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([30, 30, 200, 255]))
            .save(&thumb)
            .expect("thumb");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            ..DesktopState::default()
        };
        state.item_edits.insert(
            id,
            ItemEdit {
                turns: 0,
                flip_h: false,
                crop: Some(CropRect::from_norm(0.0, 0.0, 0.5, 1.0)),
            },
        );
        let size = |state: &DesktopState| {
            edited_tile(state, id, &thumb)
                .expect("edited")
                .map(|p| p.size())
        };
        // First paint: no database query, no disk probe — the crop of the thumbnail.
        assert_eq!(
            size(&state),
            Some((20, 20)),
            "placeholder from the thumbnail"
        );
        // Once the worker finds the original, its async decode must not
        // replace the ready tile with a placeholder for even one frame.
        state.waker = Some(Arc::new(|| {}));
        let deadline = Instant::now() + Duration::from_secs(10);
        let sharp = loop {
            let now = size(&state);
            assert!(
                now.is_some(),
                "original resolution cannot clear a ready tile"
            );
            if now == Some((10, 10)) || Instant::now() > deadline {
                break now;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            sharp,
            Some((10, 10)),
            "cropped from the original once resolved"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_crop_asked_for_before_the_picture_decoded_waits_for_its_real_orientation() {
        use crate::library::tests::seeded_library;
        let (lib, dir) = seeded_library("crop-exif-wait");
        lib.bootstrap().expect("name cache");
        let incoming = dir.join("incoming");
        std::fs::create_dir_all(&incoming).expect("incoming");
        // Stored 8 × 4 with EXIF orientation 6: displayed 4 × 8.
        std::fs::write(
            incoming.join("sideways.jpg"),
            crate::edit_render::exif_jpeg_bytes(8, 4, 6),
        )
        .expect("jpeg");
        let imported = lib.import_files(
            &[incoming.join("sideways.jpg")],
            Some(phoenix_core::FolderId(3)),
            |_, _| {},
        );
        let id = imported.imported[0];
        let path = lib.resolve_original_for_item(id).expect("original");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            ..DesktopState::default()
        };
        // The record claims the unrotated size (an older import, or Eagle's own).
        let mut summary = photo(id.0, 8, 4);
        summary.ext = "jpg".into();
        state.set_window_items(vec![summary]);
        state.viewer_open = true;
        state.select_single(id);

        assert!(
            !state.begin_crop(),
            "nothing decoded yet: no guessing from the record"
        );
        assert!(state.active_crop().is_none());
        assert_eq!(state.viewer_edit.pending_crop, Some(id));
        // The stage decodes the picture (the viewer asks for it); the crop then opens by itself.
        let _ = assets::load_pixels(&path).expect("decode");
        assert!(state.poll_pending_crop());
        let session = state.active_crop().expect("crop opened");
        assert!(
            session.bounds.0 < session.bounds.1,
            "portrait box on the upright picture, got {:?}",
            session.bounds
        );
        assert_eq!(state.viewer_edit.pending_crop, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A live library with one imported image the viewer is open on, `begin_crop` not yet
    /// decoded: the state in which a crop is pending.
    fn pending_crop_state(
        tag: &str,
        bytes: &[u8],
        name: &str,
    ) -> (DesktopState, ItemId, PathBuf, PathBuf) {
        use crate::library::tests::seeded_library;
        let (lib, dir) = seeded_library(tag);
        lib.bootstrap().expect("name cache");
        let incoming = dir.join("incoming");
        std::fs::create_dir_all(&incoming).expect("incoming");
        std::fs::write(incoming.join(name), bytes).expect("file");
        let imported = lib.import_files(
            &[incoming.join(name)],
            Some(phoenix_core::FolderId(3)),
            |_, _| {},
        );
        let id = imported.imported[0];
        let path = lib.resolve_original_for_item(id).expect("original");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            ..DesktopState::default()
        };
        let mut summary = photo(id.0, 8, 4);
        summary.ext = name.rsplit('.').next().unwrap_or("jpg").into();
        state.set_window_items(vec![summary]);
        state.viewer_open = true;
        state.select_single(id);
        (state, id, path, dir)
    }

    #[test]
    fn cold_photo_lookups_coalesce_by_pane_and_keep_the_frame_during_refresh() {
        let (mut state, id, path, dir) = pending_crop_state(
            "stage-lookup",
            &crate::edit_render::exif_jpeg_bytes(8, 4, 1),
            "test.jpg",
        );
        state.inspector_extra = None;
        let (wake, woke) = mpsc::channel();
        state.waker = Some(Arc::new(move || {
            let _ = wake.send(());
        }));
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        state.viewer_path_workers[0].submit(move || {
            started.send(()).unwrap();
            let _ = blocked.recv_timeout(Duration::from_secs(5));
        });
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        let other = ItemId(9001);
        state.viewer_compare_item = Some(other);
        assert_eq!(state.viewer_photo_path(ItemId(9000)), None);
        assert_eq!(state.viewer_photo_path(id), None);
        // The secondary pane can resolve a miss while the primary worker is occupied.
        assert_eq!(state.viewer_photo_path(other), None);
        woke.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(state.drain_aux());
        assert!(state.viewer_paths.borrow().contains_key(&other));
        assert!(!state.viewer_paths.borrow().contains_key(&id));
        release.send(()).unwrap();
        woke.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(state.drain_aux());
        assert_eq!(state.viewer_photo_path(id).as_ref(), Some(&path));
        assert!(!state.viewer_paths.borrow().contains_key(&ItemId(9000)));
        state.viewer_paths.borrow_mut().get_mut(&id).unwrap().0 -= Duration::from_secs(60);
        assert_eq!(
            state.viewer_photo_path(id).as_ref(),
            Some(&path),
            "no flash on expiry"
        );
        woke.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(state.drain_aux());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn repainting_a_pending_crop_loads_the_whole_source_and_retains_the_shown_edit() {
        let (mut state, id, path, dir) = pending_crop_state(
            "stage-pending-crop",
            &crate::edit_render::exif_jpeg_bytes(8, 4, 1),
            "test.jpg",
        );
        let edit = ItemEdit {
            crop: Some(CropRect::from_norm(0.0, 0.0, 0.5, 1.0)),
            ..Default::default()
        };
        state.item_edits.insert(id, edit);
        let shown = assets::load_edited_pixels(&path, edit).unwrap();
        state.waker = Some(Arc::new(|| {}));
        state.viewer_edit.pending_crop = Some(id);
        state.viewer_edit.pending_crop_since = Some(Instant::now());
        let summary = state.edit_target().unwrap();
        assert_eq!(stage_pixels(&state, &summary).unwrap().size(), shown.size());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.poll_pending_crop() {
            assert!(
                Instant::now() < deadline,
                "the uncropped frame was never requested"
            );
            let _ = stage_pixels(&state, &summary);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(stage_pixels(&state, &summary).unwrap().size(), (8, 4));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pending_crop_that_cannot_open_is_dropped_and_leaves_other_toasts_alone() {
        let (mut state, id, path, dir) = pending_crop_state(
            "crop-pending-refused",
            &crate::edit_render::exif_jpeg_bytes(8, 4, 1),
            "a.jpg",
        );
        assert!(!state.begin_crop());
        assert_eq!(state.viewer_edit.pending_crop, Some(id));
        // The picture decodes, but a compare view is open: the crop is refused for good — the
        // wait must end instead of re-trying (and wiping toasts) every frame.
        let _ = assets::load_pixels(&path).expect("decode");
        state.viewer_compare_item = Some(ItemId(99));
        state.status_toast = Some("Saved 3 items".into());
        assert!(!state.poll_pending_crop());
        assert_eq!(state.viewer_edit.pending_crop, None);
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Saved 3 items"),
            "an unrelated toast is not ours to clear"
        );
        // Read-only ends the wait too.
        state.viewer_compare_item = None;
        state.viewer_edit.pending_crop = Some(id);
        state.prefs.read_only_mode = true;
        assert!(!state.poll_pending_crop());
        assert_eq!(state.viewer_edit.pending_crop, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_loading_toast_is_cleared_when_the_crop_opens() {
        let (mut state, id, path, dir) = pending_crop_state(
            "crop-pending-toast",
            &crate::edit_render::exif_jpeg_bytes(8, 4, 1),
            "b.jpg",
        );
        assert!(!state.begin_crop());
        assert_eq!(state.viewer_edit.pending_crop, Some(id));
        assert_eq!(state.status_toast.as_deref(), Some(CROP_LOADING_TOAST));
        let _ = assets::load_pixels(&path).expect("decode");
        assert!(state.poll_pending_crop());
        assert!(state.status_toast.is_none());
        assert!(state.viewer_edit.pending_crop_since.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pending_crop_on_an_undecodable_file_ends_in_an_error() {
        let (mut state, id, path, dir) = pending_crop_state(
            "crop-pending-corrupt",
            b"this is not a jpeg at all",
            "bad.jpg",
        );
        assert!(!state.begin_crop());
        assert_eq!(state.viewer_edit.pending_crop, Some(id));
        // The decoder worker records the failure; the next poll gives up with an error.
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.viewer_edit.pending_crop.is_some() && Instant::now() < deadline {
            state.poll_pending_crop();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(state.viewer_edit.pending_crop, None, "gave up");
        let toast = state.status_toast.clone().unwrap_or_default();
        assert!(toast.contains("could not be read"), "{toast}");
        assert!(state.active_crop().is_none());
        let _ = path;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pending_crop_that_never_decodes_times_out() {
        let (mut state, id, _path, dir) = pending_crop_state(
            "crop-pending-timeout",
            &crate::edit_render::exif_jpeg_bytes(8, 4, 1),
            "c.jpg",
        );
        // Pretend the decode is stuck: the wait began a long time ago and nothing was cached.
        state.viewer_edit.pending_crop = Some(id);
        state.viewer_edit.pending_crop_since =
            Instant::now().checked_sub(CROP_LOAD_TIMEOUT + Duration::from_secs(1));
        assert!(!state.poll_pending_crop());
        assert_eq!(state.viewer_edit.pending_crop, None);
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("too long")),
            "{:?}",
            state.status_toast
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pending_crop_is_forgotten_when_the_selection_moves_on() {
        let mut state = viewer_state(&[(1, 8, 4), (2, 8, 4)]);
        state.viewer_edit.pending_crop = Some(ItemId(1));
        state.select_single(ItemId(2));
        assert_eq!(state.viewer_edit.pending_crop, None);
    }

    #[test]
    fn shortcut_hints_follow_the_configured_bindings() {
        use crate::state::{KeyChord, ShortcutAction};
        let mut state = viewer_state(&[(1, 8, 4)]);
        let default = tip(&state, "Rotate", ShortcutAction::RotateImage);
        assert_eq!(default, "Rotate (R)");
        state.prefs.shortcuts.insert(
            ShortcutAction::RotateImage,
            KeyChord {
                key: "Q".into(),
                ctrl: false,
                alt: false,
                shift: true,
            },
        );
        assert_eq!(
            tip(&state, "Rotate", ShortcutAction::RotateImage),
            "Rotate (Shift+Q)"
        );
    }

    #[test]
    fn grayscale_toggle_converts_pixels_and_resets_cleanly() {
        let _guard = global_grayscale_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        clear_grayscale_cache();
        // Verify Rec.709 luminance conversion preserves alpha.
        let src = Pixels::from_rgba(
            3,
            1,
            vec![
                255, 0, 0, 180, // red
                0, 255, 0, 255, // green
                0, 0, 255, 64, // blue
            ],
        );
        let gray = to_grayscale_pixels(&src);
        let out = gray.with_rgba(|w, h, data| (w, h, data.to_vec())).unwrap();
        assert_eq!((out.0, out.1), (3, 1));
        assert_eq!(&out.2[0..4], &[54, 54, 54, 180]);
        assert_eq!(&out.2[4..8], &[182, 182, 182, 255]);
        assert_eq!(&out.2[8..12], &[19, 19, 19, 64]);

        // Verify `G` shortcut toggles grayscale non-destructively and `edit_reset` clears it.
        let mut state = viewer_state(&[(1, 8, 4)]);
        assert!(!state.viewer_edit.grayscale);
        let g = rune::KeyEvent {
            key: rune::Key::Text("g".into()),
            mods: rune::Mods::default(),
        };
        assert_eq!(key_core(&mut state, &g), KeyOutcome::Handled);
        assert!(state.viewer_edit.grayscale);
        assert_eq!(state.item_edit(ItemId(1)), ItemEdit::default());

        assert!(state.edit_reset());
        assert!(!state.viewer_edit.grayscale);
        assert_eq!(grayscale_cache_stats(), (0, 0));

        // Toggling grayscale on a non-image item (video) does nothing and shows no toast.
        let mut clip = photo(1, 16, 9);
        clip.kind = MediaKind::Video;
        clip.ext = "mp4".into();
        let mut video_state = DesktopState::default();
        video_state.set_window_items(vec![clip]);
        video_state.viewer_open = true;
        video_state.select_single(ItemId(1));
        video_state.status_toast = None;
        video_state.toggle_viewer_grayscale();
        assert!(!video_state.viewer_edit.grayscale);
        assert_eq!(video_state.status_toast, None);
    }

    #[test]
    fn rec709_luminance_accuracy_and_alpha_preservation() {
        let cases: &[([u8; 4], u8)] = &[
            ([0, 0, 0, 0], 0),
            ([255, 255, 255, 255], 255),
            ([255, 0, 0, 200], 54),  // 0.2126 * 255 = 54.213
            ([0, 255, 0, 128], 182), // 0.7152 * 255 = 182.376
            ([0, 0, 255, 64], 19),   // 0.0722 * 255 = 18.411 (within 1 LSB of Rec.709)
            ([128, 128, 128, 99], 128),
            ([200, 100, 50, 255], 117), // 0.2126*200 + 0.7152*100 + 0.0722*50 = 117.65
        ];
        let mut rgba = Vec::with_capacity(cases.len() * 4);
        for (px, _) in cases {
            rgba.extend_from_slice(px);
        }
        let src = Pixels::from_rgba(cases.len() as u32, 1, rgba);
        let (gray, bytes) =
            convert_pixels_rec709(&src, GRAYSCALE_MAX_ENTRY_BYTES, || false).expect("convert");
        assert_eq!(bytes, cases.len() * 4);
        let out = gray.with_rgba(|w, h, d| (w, h, d.to_vec())).unwrap();
        assert_eq!((out.0, out.1), (cases.len() as u32, 1));
        for (i, (px, expected_luma)) in cases.iter().enumerate() {
            let got = &out.2[i * 4..i * 4 + 4];
            assert_eq!(got[0], got[1]);
            assert_eq!(got[1], got[2]);
            assert!(
                (i16::from(got[0]) - i16::from(*expected_luma)).abs() <= 1,
                "pixel {i} ({px:?}): got {}, expected {expected_luma}",
                got[0]
            );
            assert_eq!(got[3], px[3], "alpha must be preserved for pixel {i}");
        }
    }

    #[test]
    fn grayscale_lru_byte_bounded_eviction_respects_recency() {
        // Budget holds exactly 2 entries of 16 bytes (2x2 RGBA = 16 bytes each).
        let mut lru = GrayscaleLru::new(32, 16, 16);
        let mk = |r: u8| {
            let src = Pixels::from_rgba(2, 2, [r, 0, 0, 255].repeat(4));
            let key = GrayscaleKey::from_pixels(&src).unwrap();
            let (gray, bytes) = convert_pixels_rec709(&src, 16, || false).unwrap();
            (key, src, gray, bytes)
        };
        let (k1, _s1, g1, b1) = mk(10);
        let (k2, _s2, g2, b2) = mk(20);
        let (k3, _s3, g3, b3) = mk(30);

        lru.insert(k1, g1, b1);
        lru.insert(k2, g2, b2);
        assert_eq!(lru.stats(), (2, 32));

        // Touch k1 so k2 becomes the least-recently-used entry.
        assert!(lru.get(k1).is_some());

        // Inserting k3 must evict k2 (not k1) and stay within the 32-byte budget.
        lru.insert(k3, g3, b3);
        assert_eq!(lru.stats(), (2, 32));
        assert!(lru.contains(k1), "recently touched k1 must stay cached");
        assert!(!lru.contains(k2), "LRU entry k2 must be evicted");
        assert!(lru.contains(k3), "newly inserted k3 must be cached");

        lru.clear();
        assert_eq!(lru.stats(), (0, 0));
    }

    #[test]
    fn grayscale_handles_over_16mp_stills_with_bounded_downscale_and_caching() {
        // Dimension calculation: <= 16 MP stays exact 1:1; > 16 MP preserves aspect ratio
        // while staying within `GRAYSCALE_MAX_ENTRY_BYTES` (64 MiB).
        assert_eq!(
            grayscale_target_dims(3840, 2160, GRAYSCALE_MAX_ENTRY_BYTES),
            (3840, 2160)
        );
        assert_eq!(
            grayscale_target_dims(4096, 4096, GRAYSCALE_MAX_ENTRY_BYTES),
            (4096, 4096)
        );
        let (w24, h24) = grayscale_target_dims(6000, 4000, GRAYSCALE_MAX_ENTRY_BYTES);
        assert!((w24 as usize) * (h24 as usize) * 4 <= GRAYSCALE_MAX_ENTRY_BYTES);
        assert!(w24 > 4000 && h24 > 2600, "24 MP stays sharp ({w24}x{h24})");
        let ratio_err = ((w24 as f64 / h24 as f64) - 1.5).abs();
        assert!(ratio_err < 0.01, "aspect ratio preserved: {w24}x{h24}");

        let (w8k, h8k) = grayscale_target_dims(8192, 8192, GRAYSCALE_MAX_ENTRY_BYTES);
        assert_eq!((w8k, h8k), (4096, 4096));

        // End-to-end >16 MP buffer (4200 x 4000 = 16.8 MP = 67.2 MiB RGBA): converts cleanly
        // into a bounded grayscale buffer and caches in the LRU on first pass.
        let pipeline = GrayscalePipeline::default();
        let mut raw = vec![0u8; 4200 * 4000 * 4];
        for px in raw.as_chunks_mut::<4>().0 {
            *px = [0, 255, 0, 200];
        }
        let big = Pixels::from_rgba(4200, 4000, raw);
        let key = GrayscaleKey::from_pixels(&big).unwrap();
        let gray = pipeline.get_or_convert_sync(&big);
        let (gw, gh, sample) = gray
            .with_rgba(|w, h, data| (w, h, [data[0], data[1], data[2], data[3]]))
            .unwrap();
        assert!((gw as usize) * (gh as usize) * 4 <= GRAYSCALE_MAX_ENTRY_BYTES);
        assert!(
            gw < 4200 && gh < 4000,
            "downscaled from 4200x4000 to {gw}x{gh}"
        );
        assert_eq!(sample, [182, 182, 182, 200]);
        assert!(
            pipeline.contains_key(key),
            ">16 MP still must be cached in the byte-bounded LRU (never re-converted per frame)"
        );
        // Second lookup is an instant LRU hit returning the cached buffer.
        assert!(matches!(
            pipeline.request_async(&big, None, true),
            GrayscaleOutcome::Ready(_)
        ));
    }

    #[test]
    fn background_grayscale_worker_converts_off_thread_and_drops_stale_generations() {
        let pipeline = GrayscalePipeline::with_limits(4 * 1024 * 1024, 1024 * 1024, 32);

        // 1. Async request returns Pending immediately and wakes caller once off-thread work ends.
        pipeline.note_active_items(Some(ItemId(1)), None);
        let img1 = Pixels::from_rgba(64, 64, [255, 0, 0, 255].repeat(64 * 64));
        let key1 = GrayscaleKey::from_pixels(&img1).unwrap();
        let ready = Arc::new((Mutex::new(false), Condvar::new()));
        let ready_cb = Arc::clone(&ready);
        let waker: GrayscaleWaker = Arc::new(move || {
            let (lock, cv) = &*ready_cb;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        });
        assert!(matches!(
            pipeline.request_async(&img1, Some(waker), true),
            GrayscaleOutcome::Pending
        ));
        {
            let (lock, cv) = &*ready;
            let mut done = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !*done {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "background grayscale worker timed out");
                done = cv.wait_timeout(done, rem).unwrap().0;
            }
        }
        assert!(pipeline.contains_key(key1));
        match pipeline.request_async(&img1, None, true) {
            GrayscaleOutcome::Ready(gray) => {
                let px = gray.with_rgba(|_, _, d| [d[0], d[1], d[2], d[3]]).unwrap();
                assert_eq!(px, [54, 54, 54, 255]);
            }
            GrayscaleOutcome::Pending => panic!("completed grayscale frame must hit cache"),
        }

        // 2. Rapid slide navigation cancels / drops stale in-flight conversion so the old slide
        // never pollutes the cache after navigating away.
        pipeline.clear();
        pipeline.note_active_items(Some(ItemId(10)), None);
        let stale_slide = Pixels::from_rgba(512, 512, [0, 255, 0, 255].repeat(512 * 512));
        let stale_key = GrayscaleKey::from_pixels(&stale_slide).unwrap();
        let active_slide = Pixels::from_rgba(64, 64, [0, 0, 255, 255].repeat(64 * 64));
        let active_key = GrayscaleKey::from_pixels(&active_slide).unwrap();

        // Slide 10 is converted but not yet published when the viewer moves on to slide 11, so
        // only the check at publish time can keep it out.
        let gate = pipeline.shared.publish_gate.lock().unwrap();
        pipeline.request_up_to_the_gate(&stale_slide);
        pipeline.note_active_items(Some(ItemId(11)), None);

        let ready2 = Arc::new((Mutex::new(false), Condvar::new()));
        let ready2_cb = Arc::clone(&ready2);
        let waker2: GrayscaleWaker = Arc::new(move || {
            let (lock, cv) = &*ready2_cb;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        });
        assert!(matches!(
            pipeline.request_async(&active_slide, Some(waker2), true),
            GrayscaleOutcome::Pending
        ));
        drop(gate);
        {
            let (lock, cv) = &*ready2;
            let mut done = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !*done {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "active slide grayscale worker timed out");
                done = cv.wait_timeout(done, rem).unwrap().0;
            }
        }
        assert!(
            pipeline.contains_key(active_key),
            "active slide must be cached"
        );
        assert!(
            !pipeline.contains_key(stale_key),
            "stale slide cancelled by navigation must NOT enter cache"
        );

        // 3. Toggling grayscale off (`clear`) cancels in-flight work and keeps cache empty.
        pipeline.note_active_items(Some(ItemId(12)), None);
        let huge_toggle = Pixels::from_rgba(512, 512, [120, 80, 40, 255].repeat(512 * 512));
        let toggle_key = GrayscaleKey::from_pixels(&huge_toggle).unwrap();
        let dropped = pipeline.dropped_stale_count();
        let gate = pipeline.shared.publish_gate.lock().unwrap();
        pipeline.request_up_to_the_gate(&huge_toggle);
        pipeline.clear();
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(30);
        while pipeline.dropped_stale_count() == dropped {
            assert!(Instant::now() < deadline, "the cancelled job never ended");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !pipeline.contains_key(toggle_key),
            "cancelled conversion after clear must never repopulate cache"
        );
        assert_eq!(pipeline.stats(), (0, 0));
        assert!(pipeline.dropped_stale_count() >= 1);

        // 4. Mid-flight cancellation callback aborts conversion cleanly without output.
        let abort_src = Pixels::from_rgba(128, 128, [10, 20, 30, 255].repeat(128 * 128));
        assert!(convert_pixels_rec709(&abort_src, GRAYSCALE_MAX_ENTRY_BYTES, || true).is_none());
    }

    #[test]
    fn animated_frames_cache_beyond_16_entries_without_thrashing() {
        // Previously GRAYSCALE_CACHE_CAP = 16 thrashed any GIF/WebP with >16 frames.
        let pipeline = GrayscalePipeline::default();
        let frames: Vec<Pixels> = (0..24u8)
            .map(|i| Pixels::from_rgba(16, 16, [i * 10, 255 - i * 10, 64, 255].repeat(16 * 16)))
            .collect();
        for frame in &frames {
            let _ = pipeline.get_or_convert_sync(frame);
        }
        let (count, bytes) = pipeline.stats();
        assert_eq!(count, 24, "all 24 animated frames must remain cached");
        assert_eq!(bytes, 24 * 16 * 16 * 4);
        // Every frame hits cache immediately on loop iteration 2.
        for frame in &frames {
            assert!(matches!(
                pipeline.request_async(frame, None, true),
                GrayscaleOutcome::Ready(_)
            ));
        }
    }

    #[test]
    fn grayscale_completion_advances_poll_epoch_for_main_and_detached_windows() {
        let _guard = global_grayscale_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        clear_grayscale_cache();

        let mut state = viewer_state(&[(1, 32, 32)]);
        // Sync initial cursors so both windows start caught up.
        let _ = state.poll_grayscale_epoch();
        let _ = state.poll_detached_grayscale_epoch();
        assert!(!state.poll_grayscale_epoch());
        assert!(!state.poll_detached_grayscale_epoch());

        let src = Pixels::from_rgba(32, 32, [255, 0, 0, 255].repeat(32 * 32));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_cb = Arc::clone(&done);
        let waker: GrayscaleWaker = Arc::new(move || {
            let (lock, cv) = &*done_cb;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        });
        assert!(matches!(
            with_grayscale_pipeline(|p| p.request_async(&src, Some(waker), true)),
            GrayscaleOutcome::Pending
        ));
        {
            let (lock, cv) = &*done;
            let mut finished = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !*finished {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "grayscale completion wake timed out");
                finished = cv.wait_timeout(finished, rem).unwrap().0;
            }
        }

        // Main window poll returns true once; detached viewer poll ALSO returns true once
        // (independent cursors so the main poll never swallows a detached window repaint).
        assert!(
            state.poll_grayscale_epoch(),
            "main on_poll hook must observe completed grayscale conversion"
        );
        assert!(!state.poll_grayscale_epoch());
        assert!(
            state.poll_detached_grayscale_epoch(),
            "detached_viewer_poll hook must independently observe completed grayscale conversion"
        );
        assert!(!state.poll_detached_grayscale_epoch());

        clear_grayscale_cache();
    }

    #[test]
    fn grayscale_lru_rejects_entries_over_max_entry_bytes_and_close_respects_any_viewer_open() {
        let mut lru = GrayscaleLru::new(64, 16, 16);
        let big = Pixels::from_rgba(4, 4, [255, 0, 0, 255].repeat(16)); // 64 bytes > 16 max_entry_bytes
        let key = GrayscaleKey::from_pixels(&big).unwrap();
        lru.insert(key, big, 64);
        assert_eq!(
            lru.stats(),
            (0, 0),
            "insert must reject entries exceeding max_entry_bytes"
        );

        let _guard = global_grayscale_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        clear_grayscale_cache();

        let mut state = viewer_state(&[(1, 8, 8)]);
        state.viewer_open = true;
        state.viewer_detached = true;
        let px = Pixels::from_rgba(8, 8, [0, 255, 0, 255].repeat(64));
        let _ = to_grayscale_pixels(&px);
        assert_eq!(grayscale_cache_stats().0, 1);

        // Closing the lightbox while the detached viewer is STILL open must keep the cache.
        state.close_viewer();
        assert!(state.any_viewer_open());
        assert_eq!(
            grayscale_cache_stats().0,
            1,
            "grayscale cache must stay warm while detached viewer remains open"
        );

        // Closing the detached viewer (leaving !any_viewer_open()) clears the cache.
        super::close_detached_viewer(&mut state);
        assert!(!state.any_viewer_open());
        assert_eq!(
            grayscale_cache_stats(),
            (0, 0),
            "closing the last open viewer must clear the grayscale cache"
        );
    }
}
