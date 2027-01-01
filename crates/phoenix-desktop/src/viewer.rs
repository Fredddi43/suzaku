//! Full-bleed image/video lightbox viewer (D5, D22, D34) in the Eagle / Muse desktop idiom.
//!
//! The viewer fills the window with a dark canvas under floating controls and a top bar
//! (close, item title/dimensions, rotate/flip, slideshow, favourite, reveal, open-external,
//! inspector and true native fullscreen toggles, plus the `-` / `100%` / `Fit` / `+` zoom group),
//! a central media stage with large previous/next edge steppers, a video transport bar and a
//! compact 78 pt bottom filmstrip of the neighbouring items of [`DesktopState::store`].
//!
//! The stage resolves the full-resolution original (`DesktopState::item_original_path`): an
//! unedited original decodes off the UI thread through `assets::load_pixels_async`, a rotated,
//! flipped or cropped one (the item's stored edit, see [`edit`]) through
//! `assets::load_edited_pixels_async`, so live libraries show the real file rather than a
//! thumbnail. `viewer_compare_item` splits the stage into a side-by-side comparator,
//! `viewer_inspector_open` docks the metadata inspector and `viewer_chrome_hidden` strips every
//! control without resizing the media. The fullscreen toggle reads the
//! window's own `Cx::is_full_screen` and asks the OS through `Tx::set_full_screen`, so leaving full
//! screen from the OS never leaves the chrome out of step.
//!
//! Videos play on the stage through `rune::Player` under a 2-row glass transport dock: a
//! full-width timeline (draggable playhead, A–B section highlight) over −10 s / −5 s / play /
//! +5 s / +10 s / frame step / timecode and A–B repeat, a `0.1×`–`4×` speed stepper, loop, mute,
//! volume, Open in Default Player and fullscreen. Controls drop by priority so the dock always
//! fits the clip. [`handle_video_key`] maps VLC-style keys (arrows seek ±5 s when
//! `prefs.video_arrow_seek` is on, Shift ±3 s, Alt ±10 s, Ctrl ±30 s, `J`, `,`/`.`/`E`,
//! `[`/`]`/`=`, `Shift+L`/`B` for A–B, `N`/`P` for items, `M`, media keys). Mute, volume, speed
//! and loop persist in the prefs; `prefs.video_global_mute` mutes every surface.
//! The player extras live in `viewer/player_ui.rs`: a speed menu, a captions menu (sidecar and
//! hand-loaded `.srt` / `.vtt` / `.ass`, drawn by the viewer because the native player has no
//! subtitle tracks), a "more" menu (save frame, stats, shortcuts, zoom to fill, aspect ratio, window
//! on top), a seek-bar hover bubble with a frame preview and chapter title, chapter ticks and stats
//! read with `ffprobe` (`viewer/media_info.rs`), elapsed/remaining time, `0`–`9` jump keys,
//! click-vs-double-click debouncing and a per-file resume position (`viewer/resume.rs`).
//! PDFs, audio and every other non-still file get a file card instead of a zoomable photo:
//! the library preview (thumbnail or format glyph), the file's name, details and path, and
//! buttons to open the default app or show the original in the file manager.
//!
//! Zoom and pan are pure functions ([`zoom_in`], [`zoom_out`], [`zoom_fit`], [`clamp_pan`]) so
//! the same math is testable without a runtime and the UI cannot drift from it; `100%` is derived
//! from the item's pixel width over the width `aspect_fit` gives it, so it never repeats `Fit`. Video playback
//! is abstracted by [`VideoPlaybackBackend`] and its [`PlaybackState`] snapshot: `rune-media`'s
//! `Player` backs it on macOS/Windows and an FFmpeg → `NativeSurface` pipeline on Linux (D5).
//! Until the platform backend is attached, [`HeadlessPlayback`] and the per-item session below
//! hold the transport state the chrome renders.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use phoenix_core::{ItemId, MediaKind};
use phoenix_protocol::ItemSummary;
use rune::{
    Align, Color, Cursor, Cx, Drag, El, Icon, ImageFilter, LineCap, Phase, Pixels, Player,
    PlayerState, PointerButton, PointerEvent, Shape, Side, SurfaceFit, TextEdit, Transition, Tx,
    WheelEvent, col, el, icon, row, text, text_input,
};

pub(crate) mod edit;
pub(crate) mod media_info;
mod player_ui;
mod resume;
mod subs;

use crate::assets;
use crate::panel_dock::{DockHeader, DockPanel};
use crate::state::{DesktopState, ViewerWheelMode};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TOOLBAR_HEIGHT, TYPE_BODY_MEDIUM, TYPE_BODY_SEMIBOLD, TYPE_CONTROL_MEDIUM,
    TYPE_META, TYPE_MICRO, TYPE_MICRO_CONTROL, TYPE_MICRO_TABULAR, TYPE_TITLE, rgba,
};

/// Darkest supported viewer zoom.
pub const VIEWER_MIN_ZOOM: f32 = 0.25;
/// Largest supported viewer zoom.
pub const VIEWER_MAX_ZOOM: f32 = 8.0;
/// Multiplicative step applied by the `+` / `-` controls.
pub const VIEWER_ZOOM_STEP: f32 = 1.25;

/// Slowest supported playback rate (slow-mo).
pub const MIN_PLAYBACK_RATE: f32 = 0.1;
/// Fastest supported playback rate.
pub const MAX_PLAYBACK_RATE: f32 = 4.0;
/// Slow-mo / fast-forward ladder walked by `[` / `]` and the transport speed stepper.
pub const SPEED_LADDER: [f32; 10] = [0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];
/// Shortest A–B section the repeat accepts.
pub const AB_MIN_SPAN_MS: u64 = 200;
/// Repaint interval while a video plays or seeks, so the timeline and A–B repeat track at 30 Hz.
pub const VIDEO_WAKE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(33);

/// Full-bleed canvas behind the media: the design's `--win` dark canvas (`#0b0b0d`), which the
/// viewer keeps in both themes.
#[cfg(test)]
const VIEWER_CANVAS: Color = rgba(11, 11, 13, 1.0);
/// Height of the crisp docked top bar: the shared desktop chrome height, so the viewer's bar
/// lines up with the window toolbar behind it.
const TOP_BAR_HEIGHT: f32 = TOOLBAR_HEIGHT;
/// Bottom filmstrip band (its controls sit inside it).
const FILMSTRIP_HEIGHT: f32 = 78.0;
/// Filmstrip thumbnail height; each tile's width follows its item's aspect ratio.
const FILMSTRIP_THUMB_HEIGHT: f32 = 60.0;
/// Corner radius of the compact filmstrip thumbnails.
const FILMSTRIP_RADIUS: f32 = 4.0;
/// Crisp corner radius of the stage photo, matching the filmstrip thumbnails.
const STAGE_RADIUS: f32 = 4.0;
/// Neighbouring items rendered on each side of the active one (the strip scrolls).
const FILMSTRIP_NEIGHBOURS: usize = 25;
/// Insets for the two floating navigation buttons.
const STAGE_INSET: f32 = 12.0;
const STEP_SIZE: f32 = 40.0;
/// Gap between the two images in Compare.
const STAGE_GAP: f32 = 12.0;
/// Caret size inside the edge stepping buttons.
const STEP_ICON: f32 = 20.0;
/// Square box of every top-bar action button.
const ACTION_BUTTON: f32 = 28.0;
/// Corner radius of the top-bar action buttons.
const ACTION_RADIUS: f32 = ui::RADIUS_CONTROL;
/// Glyph size inside the top-bar action buttons: large enough to read at a glance.
const ACTION_ICON: f32 = 17.0;
/// Resting fill of an idle action button on the dark bar (clean borderless floating icons).
const ACTION_FILL: Color = Color::TRANSPARENT;
/// Hairline around an idle action button (none at rest — no boxy clutter!).
const ACTION_BORDER: Color = Color::TRANSPARENT;
/// Height a comparator pane loses to its caption row and the Exit-compare bar, so pan limits
/// describe the box that is actually drawn.
const COMPARE_FOOTER: f32 = 53.0;

// ---------------------------------------------------------------------------
// Zoom / pan
// ---------------------------------------------------------------------------

/// Clamps any zoom factor into the supported `0.25..=8.0` range; a non-finite factor fits
/// (`1.0`) so a corrupt saved value cannot blank the stage.
pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(VIEWER_MIN_ZOOM, VIEWER_MAX_ZOOM)
    } else {
        1.0
    }
}

/// One zoom step in: `zoom * 1.25`, clamped to [`VIEWER_MAX_ZOOM`].
pub fn zoom_in(zoom: f32) -> f32 {
    clamp_zoom(clamp_zoom(zoom) * VIEWER_ZOOM_STEP)
}

/// One zoom step out: `zoom / 1.25`, clamped to [`VIEWER_MIN_ZOOM`].
pub fn zoom_out(zoom: f32) -> f32 {
    clamp_zoom(clamp_zoom(zoom) / VIEWER_ZOOM_STEP)
}

/// Fit-to-window zoom. The stage sizes the media with `aspect_fit`, so the natural fit is
/// `1.0`; the helper keeps the reset path explicit and in one place.
pub fn zoom_fit() -> f32 {
    1.0
}

/// Width of a `ratio`-shaped box fitted into `stage`: what `aspect_fit` gives the media at
/// `zoom = 1.0`. `0.0` when the stage or ratio cannot describe a box.
fn fit_extent(ratio: f32, stage: (f32, f32)) -> f32 {
    if stage.0 <= 0.0 || stage.1 <= 0.0 || !ratio.is_finite() || ratio <= 0.0 {
        return 0.0;
    }
    if stage.0 / stage.1 >= ratio {
        stage.1 * ratio
    } else {
        stage.0
    }
}

/// The zoom that draws the photo at its own pixel size. `1.0` is *fit*, so actual size is the
/// item's pixel width over the fitted width; an item smaller than the stage, or one with no
/// pixels, stays at fit (the zoom floor is `1.0`).
///
/// A quarter turn swaps the axes, so the fitted width then holds the photo's *height* in pixels.
/// `scale` converts layout points to device pixels, so one image pixel lands on one screen pixel.
fn zoom_actual(
    state: &DesktopState,
    active: Option<&ItemSummary>,
    stage: (f32, f32),
    scale: f32,
) -> f32 {
    let Some(item) = active else {
        return zoom_fit();
    };
    let fitted = fit_extent(stage_ratio(state, item), stage);
    // The displayed picture's own width in pixels: crop and orientation applied.
    let native = edit::view_dims(state, item).0 as f32;
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    if fitted <= 0.0 || native == 0.0 {
        return zoom_fit();
    }
    clamp_zoom(native / (fitted * scale))
}

/// Only the docked inspector takes space away from the picture. Toolbar, arrows and
/// filmstrip are overlays, so zoom, pan and the loupe always use the same coordinates.
fn stage_bounds(window: (f32, f32), inspector_width: f32) -> (f32, f32) {
    (
        (window.0 - inspector_width.max(0.0)).max(0.0),
        window.1.max(0.0),
    )
}

/// Interactive edges such as crop handles and the compare footer need clearance.
#[derive(Clone, Copy)]
struct StageLayout {
    size: (f32, f32),
    side: f32,
    top: f32,
    bottom: f32,
}

impl StageLayout {
    fn new(state: &DesktopState, active: Option<&ItemSummary>, bounds: (f32, f32)) -> Self {
        let crop = state.active_crop().is_some();
        let inset = crop
            || state.viewer_compare_item.is_some()
            || active.is_some_and(|it| it.kind != MediaKind::Video && is_file_card_kind(it.kind));
        let (side, top, bottom) = if inset {
            (
                STAGE_INSET * 2.0 + STEP_SIZE,
                TOP_BAR_HEIGHT + 12.0,
                FILMSTRIP_HEIGHT + if crop { 100.0 } else { 12.0 },
            )
        } else {
            (0.0, 0.0, 0.0)
        };
        let size = (
            (bounds.0 - side * 2.0).max(0.0),
            (bounds.1 - top - bottom).max(0.0),
        );
        Self {
            size,
            side,
            top,
            bottom,
        }
    }
}

/// Clamps a pan offset so the fitted media can never be dragged off its stage: at `zoom` the
/// overflow per side is `stage * (zoom - 1) / 2`, and that is the largest allowed offset. At
/// fit zoom (`1.0`), and for non-finite values, the offset collapses to the centre.
pub fn clamp_pan(pan: (f32, f32), zoom: f32, stage: (f32, f32)) -> (f32, f32) {
    let zoom = clamp_zoom(zoom);
    let max_x = (stage.0.max(0.0) * (zoom - 1.0) * 0.5).max(0.0);
    let max_y = (stage.1.max(0.0) * (zoom - 1.0) * 0.5).max(0.0);
    let axis = |value: f32, limit: f32| {
        if value.is_finite() {
            value.clamp(-limit, limit)
        } else {
            0.0
        }
    };
    (axis(pan.0, max_x), axis(pan.1, max_y))
}

/// Applies `zoom` to the viewer, re-clamping the existing pan against the new overflow so
/// zooming out never leaves the media stranded off-centre.
fn set_zoom(state: &mut DesktopState, zoom: f32, stage: (f32, f32)) {
    state.viewer_zoom = clamp_zoom(zoom);
    state.viewer_pan = clamp_pan(state.viewer_pan, state.viewer_zoom, stage);
}

/// Computes the `(zoom, pan)` for a double-click on the photo at unscaled local coordinates
/// `click_local` inside an element of size `elem_size`:
/// - When already zoomed in (`zoom > 1.05`), resets to fit (`1.0`, `(0.0, 0.0)`).
/// - Otherwise zooms to `2.0` while keeping the clicked image point stationary under the cursor,
///   clamped to the stage bounds.
pub(crate) fn double_click_zoom(
    zoom: f32,
    pan: (f32, f32),
    click_local: (f32, f32),
    elem_size: (f32, f32),
    stage: (f32, f32),
) -> (f32, (f32, f32)) {
    let cur = clamp_zoom(zoom);
    if cur > 1.05 {
        return (zoom_fit(), (0.0, 0.0));
    }
    let next = clamp_zoom(2.0);
    if !click_local.0.is_finite()
        || !click_local.1.is_finite()
        || !elem_size.0.is_finite()
        || !elem_size.1.is_finite()
        || elem_size.0 <= 0.0
        || elem_size.1 <= 0.0
    {
        return (next, (0.0, 0.0));
    }
    let u = click_local.0 - elem_size.0 * 0.5;
    let v = click_local.1 - elem_size.1 * 0.5;
    let dz = next - cur;
    let raw = (pan.0 - dz * u, pan.1 - dz * v);
    (next, clamp_pan(raw, next, stage))
}

/// Restores the fit view: `1.0` zoom, centred.
pub(crate) fn reset_zoom(state: &mut DesktopState) {
    state.viewer_zoom = zoom_fit();
    state.viewer_pan = (0.0, 0.0);
}

/// Clear the view on close or removal. Normal navigation resets zoom in
/// `select_single` only when the selection really changes.
fn reset_item_view(state: &mut DesktopState) {
    state.viewer_tap = Default::default();
    reset_zoom(state);
}

// ---------------------------------------------------------------------------
// Video playback abstraction
// ---------------------------------------------------------------------------

/// Transport snapshot rendered by the lightbox chrome and owned by the platform backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackState {
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub muted: bool,
    /// Playback speed, kept inside `MIN_PLAYBACK_RATE..=MAX_PLAYBACK_RATE`.
    pub rate: f32,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            playing: false,
            position_ms: 0,
            duration_ms: 0,
            muted: false,
            rate: 1.0,
        }
    }
}

impl PlaybackState {
    /// A paused transport for a clip of `duration_ms`, at position zero.
    pub fn for_duration(duration_ms: u64) -> Self {
        Self {
            duration_ms,
            ..Self::default()
        }
    }

    /// Fraction of the clip already played, `0.0..=1.0`; a clip with no duration reads `0.0`.
    pub fn progress(&self) -> f32 {
        if self.duration_ms == 0 {
            0.0
        } else {
            (self.position_ms as f64 / self.duration_ms as f64).clamp(0.0, 1.0) as f32
        }
    }

    /// Seeks to `position_ms`, clamped to the clip. Returns the settled position.
    pub fn scrub_to(&mut self, position_ms: u64) -> u64 {
        self.position_ms = position_ms.min(self.duration_ms);
        self.position_ms
    }

    /// Seeks to `fraction` of the clip (`0.0..=1.0`). A non-finite fraction seeks to the start.
    #[cfg(test)]
    pub fn scrub_fraction(&mut self, fraction: f32) -> u64 {
        let fraction = if fraction.is_finite() {
            f64::from(fraction).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let position = (fraction * self.duration_ms as f64).round() as u64;
        self.scrub_to(position)
    }

    /// Flips play/pause. A clip with no duration never enters the playing state, and reaching
    /// the end starts over, as a media transport replay does. Returns the new playing flag.
    pub fn toggle(&mut self) -> bool {
        if self.playing {
            self.playing = false;
            return false;
        }
        if self.duration_ms == 0 {
            return false;
        }
        if self.position_ms >= self.duration_ms {
            self.position_ms = 0;
        }
        self.playing = true;
        true
    }

    /// Sets the speed, clamped to `MIN_PLAYBACK_RATE..=MAX_PLAYBACK_RATE`; non-finite speeds
    /// settle at `1.0`. Returns the applied rate.
    pub fn set_rate(&mut self, rate: f32) -> f32 {
        self.rate = if rate.is_finite() {
            rate.clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE)
        } else {
            1.0
        };
        self.rate
    }

    /// Mutes or unmutes the transport.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Advances a playing transport by `delta_ms` of wall clock, respecting the rate, and
    /// stops at the end of the clip. A paused transport does not move. Returns the position.
    pub fn advance(&mut self, delta_ms: u64) -> u64 {
        if self.playing && self.duration_ms > 0 {
            let step = (delta_ms as f64 * f64::from(self.rate)).round() as u64;
            let position = self.position_ms.saturating_add(step).min(self.duration_ms);
            self.position_ms = position;
            if position >= self.duration_ms {
                self.playing = false;
            }
        }
        self.position_ms
    }
}

/// Platform playback backend (D5, D22): `rune-media::Player` on macOS/Windows, and an
/// FFmpeg → `NativeSurface` pipeline on Linux and for exotic codecs. Implementations own the
/// real clock; the chrome only reads [`Self::state`].
#[cfg(test)]
pub trait VideoPlaybackBackend {
    /// Current transport snapshot.
    fn state(&self) -> &PlaybackState;
    /// Starts playback.
    fn play(&mut self);
    /// Pauses playback.
    fn pause(&mut self);
    /// Seeks to `position_ms`, clamped to the clip.
    fn scrub_to(&mut self, position_ms: u64);
    /// Sets the playback speed, clamped to the supported range.
    fn set_rate(&mut self, rate: f32);
    /// Mutes or unmutes the transport.
    fn set_muted(&mut self, muted: bool);

    /// Flips play/pause and returns the new playing flag.
    fn toggle(&mut self) -> bool {
        if self.state().playing {
            self.pause();
        } else {
            self.play();
        }
        self.state().playing
    }
}

/// Deterministic backend used before a platform player is attached (and by headless tests):
/// it holds a [`PlaybackState`] and applies the same clamps as the real transports.
#[cfg(test)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeadlessPlayback {
    state: PlaybackState,
}

#[cfg(test)]
impl HeadlessPlayback {
    /// A paused backend for a clip of `duration_ms`.
    pub fn new(duration_ms: u64) -> Self {
        Self {
            state: PlaybackState::for_duration(duration_ms),
        }
    }
}

#[cfg(test)]
impl VideoPlaybackBackend for HeadlessPlayback {
    fn state(&self) -> &PlaybackState {
        &self.state
    }

    fn play(&mut self) {
        let state = &mut self.state;
        if state.duration_ms == 0 {
            return;
        }
        if state.position_ms >= state.duration_ms {
            state.position_ms = 0;
        }
        state.playing = true;
    }

    fn pause(&mut self) {
        self.state.playing = false;
    }

    fn scrub_to(&mut self, position_ms: u64) {
        self.state.scrub_to(position_ms);
    }

    fn set_rate(&mut self, rate: f32) {
        self.state.set_rate(rate);
    }

    fn set_muted(&mut self, muted: bool) {
        self.state.set_muted(muted);
    }
}

struct NativeVideoSession {
    item_id: ItemId,
    path: PathBuf,
    player: Player,
    /// Effective mute applied to the player (`video_global_mute || video_muted`).
    muted: bool,
    volume: f32,
    rate: f32,
    looping: bool,
    /// Set once the native player has rendered its first decoded frame so subsequent seeks never
    /// flash the Frame-0 poster thumbnail back onto the stage.
    ever_ready: bool,
}

/// A–B section repeat state for one clip: off, `A` marked, or looping `A..B`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AbLoop {
    /// No section repeat.
    #[default]
    Off,
    /// `A` is marked; the next press marks `B`.
    A { a_ms: u64 },
    /// Continuous repeat of `a_ms..b_ms`.
    Looping { a_ms: u64, b_ms: u64 },
}

impl AbLoop {
    /// The next state when the A–B button (or `Shift+L` / `B`) is pressed at `pos_ms`:
    /// Off → A, A → Looping (ordered, at least [`AB_MIN_SPAN_MS`] long; a shorter span keeps
    /// the A mark), Looping → Off.
    pub fn cycle(self, pos_ms: u64) -> AbLoop {
        match self {
            AbLoop::Off => AbLoop::A { a_ms: pos_ms },
            AbLoop::A { a_ms } => {
                let (lo, hi) = (a_ms.min(pos_ms), a_ms.max(pos_ms));
                if hi - lo < AB_MIN_SPAN_MS {
                    self
                } else {
                    AbLoop::Looping { a_ms: lo, b_ms: hi }
                }
            }
            AbLoop::Looping { .. } => AbLoop::Off,
        }
    }

    /// Where the transport must jump to keep the repeat inside `A..B`, given the current
    /// position and the position seen on the previous tick: back to A once B is reached, or
    /// when the clip wrapped past its end (loop restart) from around B to before A.
    pub fn enforce(self, pos_ms: u64, last_pos_ms: Option<u64>) -> Option<u64> {
        let AbLoop::Looping { a_ms, b_ms } = self else {
            return None;
        };
        if pos_ms >= b_ms {
            return Some(a_ms);
        }
        let wrapped = last_pos_ms.is_some_and(|last| last + 40 >= b_ms && last > pos_ms);
        (pos_ms + 40 < a_ms && wrapped).then_some(a_ms)
    }

    /// The `A` mark, if any.
    pub fn a_ms(self) -> Option<u64> {
        match self {
            AbLoop::Off => None,
            AbLoop::A { a_ms } | AbLoop::Looping { a_ms, .. } => Some(a_ms),
        }
    }

    /// Transport button label: `A–B`, `A 0:12 → …` or `A 0:12–0:24`.
    pub fn label(self) -> String {
        match self {
            AbLoop::Off => "A–B".to_string(),
            AbLoop::A { a_ms } => format!("A {} → …", format_timecode(a_ms)),
            AbLoop::Looping { a_ms, b_ms } => {
                format!("A {}–{}", format_timecode(a_ms), format_timecode(b_ms))
            }
        }
    }
}

/// The A–B repeat of one item plus the last observed position (for loop-wrap detection).
#[derive(Debug, Clone, Copy)]
struct AbSession {
    item: ItemId,
    ab: AbLoop,
    last_pos_ms: Option<u64>,
}

/// Clamps a playback rate to `MIN_PLAYBACK_RATE..=MAX_PLAYBACK_RATE` (`1.0` when non-finite).
pub fn clamp_rate(rate: f32) -> f32 {
    if rate.is_finite() {
        rate.clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE)
    } else {
        1.0
    }
}

/// The next rung of [`SPEED_LADDER`] above (`dir > 0`) or below (`dir < 0`) `rate`, staying at
/// the ends; `dir == 0` resets to `1×`.
pub fn speed_step(rate: f32, dir: i32) -> f32 {
    let rate = clamp_rate(rate);
    match dir.signum() {
        1 => SPEED_LADDER
            .iter()
            .copied()
            .find(|r| *r > rate + 0.001)
            .unwrap_or(MAX_PLAYBACK_RATE),
        -1 => SPEED_LADDER
            .iter()
            .rev()
            .copied()
            .find(|r| *r < rate - 0.001)
            .unwrap_or(MIN_PLAYBACK_RATE),
        _ => 1.0,
    }
}

/// `0.1×`, `0.25×`, `1×`, `1.5×`: the rate with trailing zeros trimmed.
pub fn format_rate(rate: f32) -> String {
    let fixed = format!("{:.2}", clamp_rate(rate));
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}×")
}

/// Effective mute for every video surface: the global override or the player's own mute.
pub fn effective_video_mute(prefs: &crate::state::DesktopPreferences) -> bool {
    prefs.video_global_mute || prefs.video_muted
}

const ANIM_MAX_FRAMES: usize = 240;
const ANIM_MAX_EDGE: u32 = 1440;
const ANIM_CACHE_ENTRIES: usize = 3;
const PDF_PAGE_TIMEOUT: Duration = Duration::from_secs(8);
const PDF_CACHE_MAX_PAGES: usize = 16;

#[derive(Clone)]
enum AnimLoadState {
    Loading,
    Ready {
        frames: Arc<Vec<(Pixels, u32)>>,
        truncated: bool,
    },
    Failed(String),
}

struct AnimatedSession {
    item_id: ItemId,
    path: PathBuf,
    edit: phoenix_core::ItemEdit,
    load: AnimLoadState,
    frame_idx: usize,
    playing: bool,
    last_step_s: f64,
    /// Set when `Loading -> Ready|Failed` is promoted so the very next `tick_animated_session`
    /// triggers a repaint (even for single-frame or failed animations, and even if
    /// `video_wake_interval` promoted the entry earlier in the same poll).
    needs_paint: bool,
}

#[derive(Default)]
struct AnimDecodeCache {
    generation: u64,
    entries: std::collections::VecDeque<((PathBuf, phoenix_core::ItemEdit), AnimLoadState)>,
}

fn anim_cache() -> &'static Mutex<AnimDecodeCache> {
    static CACHE: OnceLock<Mutex<AnimDecodeCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

#[derive(Clone)]
enum PdfPageState {
    Loading(Arc<()>),
    Ready(Pixels),
    Failed,
}

struct PdfPreviewSession {
    item_id: ItemId,
    path: PathBuf,
    page_count: Option<usize>,
    count_loaded: bool,
    current_page: usize,
    pages: HashMap<usize, PdfPageState>,
    order: std::collections::VecDeque<usize>,
}

#[derive(Default)]
struct PdfDecodeCache {
    generation: u64,
    counts: HashMap<PathBuf, Option<usize>>,
    pages: HashMap<(PathBuf, usize), PdfPageState>,
    order: std::collections::VecDeque<(PathBuf, usize)>,
}

impl PdfDecodeCache {
    // A retry or an eviction can replace the same page while its old renderer is running.
    // Only the worker that installed this exact Loading entry may complete it.
    fn finish_page(
        &mut self,
        key: &(PathBuf, usize),
        request: &Arc<()>,
        result: PdfPageState,
    ) -> bool {
        if let Some(slot) = self.pages.get_mut(key)
            && matches!(slot, PdfPageState::Loading(active) if Arc::ptr_eq(active, request))
        {
            *slot = result;
            return true;
        }
        false
    }

    fn remove_page(&mut self, key: &(PathBuf, usize)) {
        self.pages.remove(key);
        self.order.retain(|k| k != key);
    }
}

fn pdf_cache() -> &'static Mutex<PdfDecodeCache> {
    static CACHE: OnceLock<Mutex<PdfDecodeCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

thread_local! {
    /// Transport state per item, keyed by id, so stepping through the filmstrip keeps each
    /// clip's position. Used in headless tests and as the fallback when native playback is
    /// unavailable (e.g. Linux or unsupported container).
    static PLAYBACK: RefCell<HashMap<ItemId, PlaybackState>> = RefCell::new(HashMap::new());
    /// Live hardware-accelerated video/audio player (`rune::Player`: Media Foundation + D3D12 +
    /// WASAPI on Windows, AVFoundation + Metal + CoreAudio on macOS).
    static NATIVE_PLAYER: RefCell<Option<NativeVideoSession>> = const { RefCell::new(None) };
    /// Decoded frames and playback state for the active animated image (GIF/APNG/WebP).
    static ANIM_SESSION: RefCell<Option<AnimatedSession>> = const { RefCell::new(None) };
    /// Page count and cached rendered page previews for the active PDF item.
    static PDF_PREVIEW: RefCell<Option<PdfPreviewSession>> = const { RefCell::new(None) };
    /// Cached specimen preview & font metadata for the active font item.
    static FONT_PREVIEW: RefCell<Option<FontPreviewSession>> = const { RefCell::new(None) };
    /// Cached studio 3D preview & mesh metadata for the active 3D model item.
    static MODEL3D_PREVIEW: RefCell<Option<Model3dPreviewSession>> = const { RefCell::new(None) };
    /// Where the current pan gesture started, so a drag is measured from the pressed offset
    /// instead of compounding frame to frame.
    static PAN_ANCHOR: Cell<Option<(f32, f32)>> = const { Cell::new(None) };
    /// A–B section repeat of the active clip (reset when another item becomes active).
    static AB_LOOP: Cell<Option<AbSession>> = const { Cell::new(None) };
    /// Timeline fraction under the pointer while the playhead is dragged, so the thumb follows
    /// the pointer instead of snapping back to the (still seeking) player position.
    static SCRUB_DRAG: Cell<Option<(ItemId, f32)>> = const { Cell::new(None) };
    /// Whether the active timeline drag moved off its initial press point (so a simple click only
    /// fires one exact seek instead of exact -> keyframe -> exact).
    static SCRUB_DRAG_MOVED: Cell<bool> = const { Cell::new(false) };
    /// Last fast-seek timestamp during timeline dragging to avoid flooding the decoder queue.
    static LAST_FAST_SEEK: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    /// Recent seek target `(item_id, ms, at)` so rapid ±5s/±10s skips accumulate cleanly instead
    /// of re-seeking relative to a stale pre-seek position.
    static PENDING_SEEK_TARGET: Cell<Option<(ItemId, u64, std::time::Instant)>> = const { Cell::new(None) };
    /// Last pointer coordinates observed over the video stage so synthetic same-coordinate
    /// `WM_MOUSEMOVE` events (e.g. when the dock hides on unpause) do not reset the idle timer.
    static LAST_VIDEO_POINTER_POS: Cell<Option<(f32, f32)>> = const { Cell::new(None) };
    /// Set when a newly opened video starts in autoplay mode so its overlay stays hidden until
    /// the user moves the pointer or pauses.
    static AUTOPLAY_OVERLAY_HIDDEN: Cell<Option<ItemId>> = const { Cell::new(None) };
    /// Whether the pointer is over the timeline (thickens the rail).
    static TIMELINE_HOVER: Cell<bool> = const { Cell::new(false) };
}

/// Drops the A–B repeat and scrub-drag target when `active` is no longer the clip they belong to.
fn sync_ab_item(active: Option<ItemId>) {
    AB_LOOP.with(|cell| {
        if cell.get().is_some_and(|s| Some(s.item) != active) {
            cell.set(None);
        }
    });
    SCRUB_DRAG.with(|cell| {
        if cell.get().is_some_and(|(id, _)| Some(id) != active) {
            cell.set(None);
            SCRUB_DRAG_MOVED.with(|m| m.set(false));
            LAST_FAST_SEEK.with(|t| t.set(None));
        }
    });
    PENDING_SEEK_TARGET.with(|cell| {
        if cell.get().is_some_and(|(id, _, _)| Some(id) != active) {
            cell.set(None);
        }
    });
}

/// The A–B repeat of `item` (`Off` when another clip owns the repeat).
pub fn ab_loop_for(item: ItemId) -> AbLoop {
    AB_LOOP.with(|cell| {
        cell.get()
            .filter(|s| s.item == item)
            .map_or(AbLoop::Off, |s| s.ab)
    })
}

fn set_ab_loop(item: ItemId, ab: AbLoop) {
    AB_LOOP.with(|cell| {
        cell.set((ab != AbLoop::Off).then_some(AbSession {
            item,
            ab,
            last_pos_ms: None,
        }));
    });
}

/// The A–B repeat of the active video.
#[cfg(test)]
pub fn active_video_ab_loop(state: &DesktopState) -> AbLoop {
    active_summary(state).map_or(AbLoop::Off, |it| ab_loop_for(it.id))
}

/// Pushes the persisted transport prefs (effective mute, volume, rate, loop) to the live player
/// when they differ from what it last received.
fn apply_prefs_to_native(state: &DesktopState) {
    let muted = effective_video_mute(&state.prefs);
    let volume = state.prefs.video_volume.clamp(0.0, 1.0);
    let rate = clamp_rate(state.prefs.video_rate);
    let looping = state.prefs.video_looping;
    NATIVE_PLAYER.with(|slot| {
        if let Some(sess) = slot.borrow_mut().as_mut() {
            if sess.muted != muted {
                sess.muted = muted;
                sess.player.set_muted(muted);
            }
            if (sess.volume - volume).abs() > 0.001 {
                sess.volume = volume;
                sess.player.set_volume(volume);
            }
            if (sess.rate - rate).abs() > 0.001 {
                sess.rate = rate;
                sess.player.set_rate(rate);
            }
            if sess.looping != looping {
                sess.looping = looping;
                sess.player.set_looping(looping);
            }
        }
    });
}

/// Ensures the live hardware-accelerated `rune::Player` is attached to `item`'s video file
/// (only in live interactive sessions where `state.waker.is_some()` and the file exists on disk),
/// and keeps a reused session in step with the persisted prefs (Global Mute toggled in Settings
/// reaches the playing clip at once).
fn is_playable_media(item: &ItemSummary) -> bool {
    item.kind == MediaKind::Video || is_audio_ext(&item.ext)
}

fn is_pdf_ext(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("pdf")
}

fn is_font_ext(ext: &str) -> bool {
    phoenix_media::font::is_font_ext(ext)
}

pub(crate) fn is_url_ext(ext: &str) -> bool {
    phoenix_core::bookmark::is_url_ext(ext)
}

/// Whether the item currently shown in the viewer is a `.url` web bookmark.
pub(crate) fn active_is_bookmark(state: &DesktopState) -> bool {
    state
        .selected_item
        .and_then(|id| state.store.get_by_id(id))
        .is_some_and(|item| is_url_ext(&item.ext))
}

fn is_model3d_ext(ext: &str) -> bool {
    phoenix_media::model3d::is_3d_model_ext(ext)
}

#[derive(Clone)]
enum PreviewRenderState {
    Loading,
    Ready(Pixels),
    Failed,
}

struct BoundedFifoCache<K, V> {
    entries: HashMap<K, V>,
    order: std::collections::VecDeque<K>,
    max_entries: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V> BoundedFifoCache<K, V> {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: std::collections::VecDeque::new(),
            max_entries,
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    fn insert(&mut self, key: K, value: V) {
        if self.max_entries == 0 {
            return;
        }
        if self.entries.contains_key(&key) {
            self.order.retain(|k| k != &key);
        } else {
            while self.entries.len() >= self.max_entries {
                if let Some(old) = self.order.pop_front() {
                    self.entries.remove(&old);
                } else {
                    break;
                }
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

enum MetaUpdate<M> {
    Unchanged,
    Replace(Option<M>),
    InsertNoneIfMissing,
}

struct PreviewJobOutput<M> {
    meta: MetaUpdate<M>,
    render: Option<PreviewRenderState>,
}

trait PreviewWorkerSpec: 'static {
    type Key: Eq + std::hash::Hash + Clone + Send + 'static;
    type Meta: Clone + Send + 'static;
    type Payload: Send + 'static;

    const THREAD_NAME: &'static str;
    const RENDER_CACHE_MAX_ENTRIES: usize;
    const META_CACHE_MAX_ENTRIES: usize;

    fn key_path(key: &Self::Key) -> &Path;

    fn execute(
        key: &Self::Key,
        payload: Self::Payload,
        need_meta: bool,
        is_stale: &dyn Fn() -> bool,
    ) -> PreviewJobOutput<Self::Meta>;
}

struct PreviewJob<S: PreviewWorkerSpec> {
    key: S::Key,
    payload: S::Payload,
    need_meta: bool,
    clear_gen: u64,
    waker: rune::Waker,
}

struct PreviewState<S: PreviewWorkerSpec> {
    renders: BoundedFifoCache<S::Key, PreviewRenderState>,
    meta: BoundedFifoCache<PathBuf, Option<S::Meta>>,
    pending: Option<PreviewJob<S>>,
    in_flight: Option<S::Key>,
    worker_started: bool,
}

impl<S: PreviewWorkerSpec> PreviewState<S> {
    fn new() -> Self {
        Self {
            renders: BoundedFifoCache::new(S::RENDER_CACHE_MAX_ENTRIES),
            meta: BoundedFifoCache::new(S::META_CACHE_MAX_ENTRIES),
            pending: None,
            in_flight: None,
            worker_started: false,
        }
    }

    fn apply_meta(&mut self, path: PathBuf, update: MetaUpdate<S::Meta>) {
        match update {
            MetaUpdate::Unchanged => {}
            MetaUpdate::Replace(meta) => self.meta.insert(path, meta),
            MetaUpdate::InsertNoneIfMissing => {
                if !self.meta.contains_key(&path) {
                    self.meta.insert(path, None);
                }
            }
        }
    }
}

struct PreviewShared<S: PreviewWorkerSpec> {
    state: Mutex<PreviewState<S>>,
    condvar: std::sync::Condvar,
    /// Bumped on every `clear()` so any in-flight worker job targeting a
    /// cleared/locked library or closed viewer is discarded without touching the cache.
    clear_gen: std::sync::atomic::AtomicU64,
    /// Bumped whenever a background preview or metadata load finishes, polled by
    /// `main.rs::on_poll` and `viewer.rs::detached_viewer_poll`.
    completion_epoch: std::sync::atomic::AtomicU64,
    /// Lock-free hint indicating whether the cache or pending slot holds data.
    active: std::sync::atomic::AtomicBool,
}

struct PreviewPipeline<S: PreviewWorkerSpec> {
    shared: Arc<PreviewShared<S>>,
}

impl<S: PreviewWorkerSpec> PreviewPipeline<S> {
    fn new() -> Self {
        Self {
            shared: Arc::new(PreviewShared {
                state: Mutex::new(PreviewState::new()),
                condvar: std::sync::Condvar::new(),
                clear_gen: std::sync::atomic::AtomicU64::new(1),
                completion_epoch: std::sync::atomic::AtomicU64::new(0),
                active: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    fn ensure_worker_started(&self, state: &mut PreviewState<S>) {
        if state.worker_started {
            return;
        }
        let shared = Arc::clone(&self.shared);
        if std::thread::Builder::new()
            .name(S::THREAD_NAME.into())
            .spawn(move || Self::worker_loop(shared))
            .is_ok()
        {
            state.worker_started = true;
        }
    }

    fn worker_loop(shared: Arc<PreviewShared<S>>) {
        use std::sync::atomic::Ordering;
        loop {
            let job = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                while state.pending.is_none() {
                    state = shared
                        .condvar
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                let Some(job) = state.pending.take() else {
                    continue;
                };
                state.in_flight = Some(job.key.clone());
                job
            };

            let is_stale = || shared.clear_gen.load(Ordering::Acquire) != job.clear_gen;
            if is_stale() {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.in_flight = None;
                continue;
            }

            let output = S::execute(&job.key, job.payload, job.need_meta, &is_stale);

            let landed = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.in_flight = None;
                if shared.clear_gen.load(Ordering::Acquire) != job.clear_gen {
                    false
                } else {
                    let path = S::key_path(&job.key).to_path_buf();
                    state.apply_meta(path, output.meta);
                    if let Some(render) = output.render {
                        state.renders.insert(job.key, render);
                    }
                    shared.active.store(true, Ordering::Release);
                    true
                }
            };

            if landed {
                shared.completion_epoch.fetch_add(1, Ordering::Release);
                (job.waker)();
            }
        }
    }

    fn clear(&self, clear_slot: impl FnOnce()) {
        use std::sync::atomic::Ordering;
        self.shared.clear_gen.fetch_add(1, Ordering::AcqRel);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.renders.clear();
            state.meta.clear();
            state.pending = None;
            state.in_flight = None;
            self.shared.active.store(false, Ordering::Release);
        }
        clear_slot();
    }

    fn clear_if_active(&self, clear_slot: impl FnOnce()) {
        if self
            .shared
            .active
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.clear(clear_slot);
        } else {
            clear_slot();
        }
    }

    fn poll_epoch(&self, last_seen: &mut u64) -> bool {
        let now = self
            .shared
            .completion_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        if now != *last_seen {
            *last_seen = now;
            true
        } else {
            false
        }
    }

    fn sync(
        &self,
        key: S::Key,
        payload: S::Payload,
        waker: Option<rune::Waker>,
    ) -> (Option<S::Meta>, PreviewRenderState) {
        use std::sync::atomic::Ordering;
        let path = S::key_path(&key).to_path_buf();
        if let Some(waker) = waker {
            let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let cached_meta = guard.meta.get(&path).cloned();
            let need_meta = cached_meta.is_none();
            let meta = cached_meta.flatten();
            let render = if let Some(existing) = guard.renders.get(&key) {
                existing.clone()
            } else {
                let already_in_flight = guard.in_flight.as_ref() == Some(&key);
                let already_pending = guard.pending.as_ref().is_some_and(|j| j.key == key);
                if !already_in_flight && !already_pending {
                    let clear_gen = self.shared.clear_gen.load(Ordering::Acquire);
                    guard.pending = Some(PreviewJob {
                        key,
                        payload,
                        need_meta,
                        clear_gen,
                        waker,
                    });
                    self.shared.active.store(true, Ordering::Release);
                    self.ensure_worker_started(&mut guard);
                    self.shared.condvar.notify_one();
                }
                PreviewRenderState::Loading
            };
            (meta, render)
        } else {
            // Headless test mode (no waker): render synchronously and cache.
            let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let need_meta = !guard.meta.contains_key(&path);
            let render = if let Some(existing) = guard.renders.get(&key) {
                existing.clone()
            } else {
                let output = S::execute(&key, payload, need_meta, &|| false);
                guard.apply_meta(path.clone(), output.meta);
                let result = output.render.unwrap_or(PreviewRenderState::Failed);
                guard.renders.insert(key, result.clone());
                result
            };
            let meta = guard.meta.get(&path).cloned().flatten();
            self.shared.active.store(true, Ordering::Release);
            (meta, render)
        }
    }
}

struct FontPreviewSession {
    item_id: ItemId,
    sample: String,
    meta: Option<phoenix_media::font::FontMetadata>,
    render: PreviewRenderState,
}

const FONT_CACHE_MAX_ENTRIES: usize = 24;
const FONT_META_MAX_ENTRIES: usize = 64;

struct FontPreviewSpec;

impl PreviewWorkerSpec for FontPreviewSpec {
    type Key = (PathBuf, String);
    type Meta = phoenix_media::font::FontMetadata;
    type Payload = ();

    const THREAD_NAME: &'static str = "suzaku-font-specimen";
    const RENDER_CACHE_MAX_ENTRIES: usize = FONT_CACHE_MAX_ENTRIES;
    const META_CACHE_MAX_ENTRIES: usize = FONT_META_MAX_ENTRIES;

    fn key_path(key: &Self::Key) -> &Path {
        &key.0
    }

    fn execute(
        key: &Self::Key,
        _payload: Self::Payload,
        need_meta: bool,
        is_stale: &dyn Fn() -> bool,
    ) -> PreviewJobOutput<Self::Meta> {
        let meta = if need_meta {
            MetaUpdate::Replace(phoenix_media::font::inspect_font_file(&key.0))
        } else {
            MetaUpdate::Unchanged
        };
        let render = if is_stale() {
            None
        } else {
            Some(match render_font_specimen_pixels(&key.0, &key.1) {
                Some(px) => PreviewRenderState::Ready(px),
                None => PreviewRenderState::Failed,
            })
        };
        PreviewJobOutput { meta, render }
    }
}

fn with_font_pipeline<R>(f: impl FnOnce(&PreviewPipeline<FontPreviewSpec>) -> R) -> R {
    #[cfg(test)]
    {
        thread_local! {
            static TEST_PIPELINE: PreviewPipeline<FontPreviewSpec> = PreviewPipeline::new();
        }
        TEST_PIPELINE.with(f)
    }
    #[cfg(not(test))]
    {
        static PIPELINE: OnceLock<PreviewPipeline<FontPreviewSpec>> = OnceLock::new();
        f(PIPELINE.get_or_init(PreviewPipeline::new))
    }
}

/// Clears all cached font specimen bitmaps, font metadata, and pending background work, and
/// bumps the invalidation generation so any in-flight render is discarded on completion.
pub fn clear_font_preview_cache() {
    with_font_pipeline(|p| p.clear(|| FONT_PREVIEW.with(|slot| *slot.borrow_mut() = None)));
}

/// Lock-free fast path for periodic viewer-closed cleanup.
pub(crate) fn clear_font_preview_cache_if_active() {
    with_font_pipeline(|p| {
        p.clear_if_active(|| {
            FONT_PREVIEW.with(|slot| {
                if slot.borrow().is_some() {
                    *slot.borrow_mut() = None;
                }
            });
        });
    });
}

/// Returns `true` when at least one background font specimen render finished since `last_seen`.
pub fn poll_font_preview_epoch(last_seen: &mut u64) -> bool {
    with_font_pipeline(|p| p.poll_epoch(last_seen))
}

fn render_font_specimen_pixels(path: &Path, sample: &str) -> Option<Pixels> {
    let sample_opt = (!sample.trim().is_empty()).then_some(sample);
    let img = phoenix_media::font::render_font_specimen_file(
        path,
        phoenix_media::font::DEFAULT_FONT_MAX_EDGE,
        sample_opt,
    )?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some(Pixels::from_rgba(w, h, rgba.into_raw()))
}

fn sync_font_preview(state: &DesktopState, active: Option<&ItemSummary>) {
    let Some(item) = active.filter(|it| is_font_ext(&it.ext)) else {
        FONT_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let Some(path) = state.viewer_original_path(item.id) else {
        FONT_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let sample = state.viewer_font_sample_edit.text.trim().to_string();
    let key = (path, sample.clone());
    let (meta, render_state) = with_font_pipeline(|p| p.sync(key, (), state.waker.clone()));

    FONT_PREVIEW.with(|slot| {
        let mut slot = slot.borrow_mut();
        // While new sample text renders, keep showing this font's last specimen.
        let render = match (render_state, slot.take()) {
            (PreviewRenderState::Loading, Some(previous)) if previous.item_id == item.id => {
                previous.render
            }
            (render, _) => render,
        };
        *slot = Some(FontPreviewSession {
            item_id: item.id,
            sample,
            meta,
            render,
        });
    });
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Model3dRenderKey {
    path: PathBuf,
    azimuth_tenths: i32,
    elevation_tenths: i32,
    wireframe: bool,
}

struct Model3dPreviewSession {
    item_id: ItemId,
    meta: Option<phoenix_media::model3d::Model3dMetadata>,
    render: PreviewRenderState,
}

const MODEL3D_CACHE_MAX_ENTRIES: usize = 24;
const MODEL3D_META_MAX_ENTRIES: usize = 64;

struct Model3dPreviewSpec;

impl PreviewWorkerSpec for Model3dPreviewSpec {
    type Key = Model3dRenderKey;
    type Meta = phoenix_media::model3d::Model3dMetadata;
    type Payload = phoenix_media::model3d::CameraView;

    const THREAD_NAME: &'static str = "suzaku-model3d-preview";
    const RENDER_CACHE_MAX_ENTRIES: usize = MODEL3D_CACHE_MAX_ENTRIES;
    const META_CACHE_MAX_ENTRIES: usize = MODEL3D_META_MAX_ENTRIES;

    fn key_path(key: &Self::Key) -> &Path {
        &key.path
    }

    fn execute(
        key: &Self::Key,
        camera: Self::Payload,
        _need_meta: bool,
        _is_stale: &dyn Fn() -> bool,
    ) -> PreviewJobOutput<Self::Meta> {
        match render_model3d_pixels(&key.path, camera) {
            Some((px, meta)) => PreviewJobOutput {
                meta: MetaUpdate::Replace(Some(meta)),
                render: Some(PreviewRenderState::Ready(px)),
            },
            None => PreviewJobOutput {
                meta: MetaUpdate::InsertNoneIfMissing,
                render: Some(PreviewRenderState::Failed),
            },
        }
    }
}

fn with_model3d_pipeline<R>(f: impl FnOnce(&PreviewPipeline<Model3dPreviewSpec>) -> R) -> R {
    #[cfg(test)]
    {
        thread_local! {
            static TEST_PIPELINE: PreviewPipeline<Model3dPreviewSpec> = PreviewPipeline::new();
        }
        TEST_PIPELINE.with(f)
    }
    #[cfg(not(test))]
    {
        static PIPELINE: OnceLock<PreviewPipeline<Model3dPreviewSpec>> = OnceLock::new();
        f(PIPELINE.get_or_init(PreviewPipeline::new))
    }
}

/// Clears all cached 3D model preview bitmaps, mesh metadata, and pending background work, and
/// bumps the invalidation generation so any in-flight render is discarded on completion.
pub fn clear_model3d_preview_cache() {
    with_model3d_pipeline(|p| p.clear(|| MODEL3D_PREVIEW.with(|slot| *slot.borrow_mut() = None)));
}

/// Lock-free fast path for periodic viewer-closed cleanup.
pub(crate) fn clear_model3d_preview_cache_if_active() {
    with_model3d_pipeline(|p| {
        p.clear_if_active(|| {
            MODEL3D_PREVIEW.with(|slot| {
                if slot.borrow().is_some() {
                    *slot.borrow_mut() = None;
                }
            });
        });
    });
}

/// Returns `true` when at least one background 3D preview render finished since `last_seen`.
pub fn poll_model3d_preview_epoch(last_seen: &mut u64) -> bool {
    with_model3d_pipeline(|p| p.poll_epoch(last_seen))
}

fn render_model3d_pixels(
    path: &Path,
    camera: phoenix_media::model3d::CameraView,
) -> Option<(Pixels, phoenix_media::model3d::Model3dMetadata)> {
    let rendered = phoenix_media::model3d::render_model_preview_file(
        path,
        phoenix_media::model3d::DEFAULT_MODEL3D_MAX_EDGE,
        camera,
    )?;
    let rgba = rendered.image.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some((Pixels::from_rgba(w, h, rgba.into_raw()), rendered.metadata))
}

fn sync_model3d_preview(state: &DesktopState, active: Option<&ItemSummary>) {
    let Some(item) = active.filter(|it| is_model3d_ext(&it.ext)) else {
        MODEL3D_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let Some(path) = state.viewer_original_path(item.id) else {
        MODEL3D_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let camera = phoenix_media::model3d::CameraView {
        azimuth_deg: state.viewer_model3d_azimuth,
        elevation_deg: state.viewer_model3d_elevation,
        wireframe: state.viewer_model3d_wireframe,
        show_grid: true,
    };
    let key = Model3dRenderKey {
        path,
        azimuth_tenths: (camera.azimuth_deg * 10.0).round() as i32,
        elevation_tenths: (camera.elevation_deg * 10.0).round() as i32,
        wireframe: camera.wireframe,
    };
    let (meta, render_state) = with_model3d_pipeline(|p| p.sync(key, camera, state.waker.clone()));

    MODEL3D_PREVIEW.with(|slot| {
        let mut slot = slot.borrow_mut();
        // While orbiting to a new angle, keep showing this model's previous rendered frame.
        let render = match (render_state, slot.take()) {
            (PreviewRenderState::Loading, Some(previous)) if previous.item_id == item.id => {
                previous.render
            }
            (render, _) => render,
        };
        *slot = Some(Model3dPreviewSession {
            item_id: item.id,
            meta,
            render,
        });
    });
}

fn format_compact_mesh_count(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn decode_anim_entry(path: &Path, edit: phoenix_core::ItemEdit) -> AnimLoadState {
    let edit = edit.normalized();
    let has_edit = edit != phoenix_core::ItemEdit::default();
    match phoenix_media::decode::decode_animation_stream(
        path,
        ANIM_MAX_FRAMES,
        ANIM_MAX_EDGE,
        phoenix_media::decode::DEFAULT_ANIMATION_MAX_BYTES,
    ) {
        Ok(decoded) if !decoded.frames.is_empty() => {
            let frames: Vec<(Pixels, u32)> = decoded
                .frames
                .into_iter()
                .map(|f| {
                    let px = if has_edit
                        && let Some(buf) = image::RgbaImage::from_raw(
                            f.image.width,
                            f.image.height,
                            f.image.rgba.clone(),
                        ) {
                        let out =
                            assets::apply_item_edit(image::DynamicImage::ImageRgba8(buf), &edit)
                                .into_rgba8();
                        let (w, h) = out.dimensions();
                        Pixels::from_rgba(w, h, out.into_raw())
                    } else {
                        Pixels::from_rgba(f.image.width, f.image.height, f.image.rgba)
                    };
                    (px, f.delay_ms)
                })
                .collect();
            AnimLoadState::Ready {
                frames: Arc::new(frames),
                truncated: decoded.truncated,
            }
        }
        Ok(_) => AnimLoadState::Failed("Animation contains no readable frames".into()),
        Err(err) => AnimLoadState::Failed(err.to_string()),
    }
}

/// Whether `item` should play through the animated image frame player (covers both items ingested
/// as `MediaKind::AnimatedImage` and `.gif` / `.apng` items imported as `MediaKind::Image`).
pub(super) fn is_animated_image_item(item: &ItemSummary) -> bool {
    item.kind == MediaKind::AnimatedImage
        || item.ext.eq_ignore_ascii_case("gif")
        || item.ext.eq_ignore_ascii_case("apng")
}

/// Promotes a finished decode from `anim_cache()` into `ANIM_SESSION` so `on_poll` and
/// `video_wake_interval` see `AnimLoadState::Ready`/`Failed` immediately on the wake after decode
/// completes. Sets `needs_paint = true` so `tick_animated_session` always triggers a repaint and
/// anchors `last_step_s` to the poll clock before advancing Frame 0.
fn promote_loaded_anim_into_session() -> bool {
    ANIM_SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            return false;
        };
        if !matches!(sess.load, AnimLoadState::Loading) {
            return false;
        }
        let key = (sess.path.clone(), sess.edit);
        let ready = {
            let cache = anim_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache
                .entries
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, load)| load.clone())
        };
        if let Some(load) = ready
            && !matches!(load, AnimLoadState::Loading)
        {
            sess.load = load;
            sess.needs_paint = true;
            return true;
        }
        false
    })
}

/// Next wake interval needed to step the active animated image (GIF / APNG / animated WebP), or
/// `None` if paused, single-frame, or no animated image is open.
fn animated_wake_interval(item_id: ItemId, now_s: f64) -> Option<std::time::Duration> {
    promote_loaded_anim_into_session();
    ANIM_SESSION.with(|slot| {
        let guard = slot.borrow();
        let sess = guard.as_ref().filter(|s| s.item_id == item_id)?;
        let AnimLoadState::Ready { frames, .. } = &sess.load else {
            return None;
        };
        if !sess.playing || frames.len() <= 1 {
            return None;
        }
        let delay_s = f64::from(frames[sess.frame_idx].1.max(20)) / 1000.0;
        let remaining = if sess.needs_paint {
            delay_s
        } else {
            let elapsed = (now_s - sess.last_step_s).max(0.0);
            (delay_s - elapsed).clamp(0.016, delay_s)
        };
        Some(std::time::Duration::from_secs_f64(remaining))
    })
}

fn sync_animated_session(state: &DesktopState, active: Option<&ItemSummary>) {
    let Some(item) = active.filter(|it| is_animated_image_item(it)) else {
        ANIM_SESSION.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let Some(path) = state.viewer_original_path(item.id).filter(|p| p.is_file()) else {
        ANIM_SESSION.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let edit = edit::view_edit(state, item).normalized();
    let key = (path.clone(), edit);
    let cached_state = {
        let mut cache = anim_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, load)) = cache.entries.iter().find(|(k, _)| *k == key) {
            load.clone()
        } else if let Some(wake) = state.waker.clone() {
            cache.generation = cache.generation.wrapping_add(1);
            let req_gen = cache.generation;
            while cache.entries.len() >= ANIM_CACHE_ENTRIES {
                cache.entries.pop_front();
            }
            cache
                .entries
                .push_back((key.clone(), AnimLoadState::Loading));
            let worker_key = key.clone();
            std::thread::Builder::new()
                .name("suzaku-anim-decode".into())
                .spawn(move || {
                    let is_current = anim_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .generation
                        == req_gen;
                    if !is_current {
                        let mut guard = anim_cache().lock().unwrap_or_else(|e| e.into_inner());
                        guard.entries.retain(|(k, _)| *k != worker_key);
                        return;
                    }
                    let outcome = decode_anim_entry(&worker_key.0, worker_key.1);
                    let mut guard = anim_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((_, slot)) =
                        guard.entries.iter_mut().find(|(k, _)| *k == worker_key)
                    {
                        *slot = outcome;
                    }
                    drop(guard);
                    wake();
                })
                .ok();
            AnimLoadState::Loading
        } else {
            let outcome = decode_anim_entry(&path, edit);
            while cache.entries.len() >= ANIM_CACHE_ENTRIES {
                cache.entries.pop_front();
            }
            cache.entries.push_back((key, outcome.clone()));
            outcome
        }
    };

    ANIM_SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(sess) = guard.as_mut()
            && sess.item_id == item.id
            && sess.path == path
            && sess.edit == edit
        {
            let became_ready = matches!(sess.load, AnimLoadState::Loading)
                && !matches!(cached_state, AnimLoadState::Loading);
            sess.load = cached_state;
            if became_ready {
                sess.last_step_s = state.viewer_clock_s;
            }
            return;
        }
        let should_wake = matches!(
            &cached_state,
            AnimLoadState::Ready { frames, .. } if frames.len() > 1
        );
        *guard = Some(AnimatedSession {
            item_id: item.id,
            path,
            edit,
            load: cached_state,
            frame_idx: 0,
            playing: true,
            last_step_s: state.viewer_clock_s,
            needs_paint: false,
        });
        if should_wake && let Some(wake) = state.waker.as_ref() {
            wake();
        }
    });
}

fn tick_animated_session(now_s: f64) -> bool {
    promote_loaded_anim_into_session();
    ANIM_SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            return false;
        };
        if std::mem::take(&mut sess.needs_paint) {
            sess.last_step_s = now_s;
            return true;
        }
        let AnimLoadState::Ready { frames, .. } = &sess.load else {
            return false;
        };
        if !sess.playing || frames.len() <= 1 {
            return false;
        }
        let delay_s = f64::from(frames[sess.frame_idx].1.max(20)) / 1000.0;
        if now_s < sess.last_step_s {
            sess.last_step_s = now_s;
            false
        } else if now_s - sess.last_step_s >= delay_s {
            sess.frame_idx = (sess.frame_idx + 1) % frames.len();
            sess.last_step_s = now_s;
            true
        } else {
            false
        }
    })
}

fn toggle_animated_play(now_s: f64) -> bool {
    ANIM_SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            return false;
        };
        sess.playing = !sess.playing;
        sess.last_step_s = now_s;
        true
    })
}

fn step_animated_frame(delta: isize) {
    ANIM_SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(sess) = guard.as_mut()
            && let AnimLoadState::Ready { frames, .. } = &sess.load
            && !frames.is_empty()
        {
            sess.playing = false;
            let len = frames.len() as isize;
            sess.frame_idx = (sess.frame_idx as isize + delta).rem_euclid(len) as usize;
        }
    });
}

fn seek_animated_frame(idx: usize) {
    ANIM_SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(sess) = guard.as_mut()
            && let AnimLoadState::Ready { frames, .. } = &sess.load
            && !frames.is_empty()
        {
            sess.frame_idx = idx.min(frames.len() - 1);
        }
    });
}

fn render_pdf_page_pixels(path: &std::path::Path, page: usize) -> Option<Pixels> {
    let decoded = phoenix_media::decode::render_pdf_page_image(path, page, 1600, PDF_PAGE_TIMEOUT)?;
    Some(Pixels::from_rgba(
        decoded.width,
        decoded.height,
        decoded.rgba,
    ))
}

fn ensure_pdf_page_requested(path: &Path, page: usize, wake: Option<rune::Waker>) -> PdfPageState {
    let key = (path.to_path_buf(), page);
    let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = cache.pages.get(&key) {
        return state.clone();
    }
    if let Some(wake) = wake {
        while cache.pages.len() >= PDF_CACHE_MAX_PAGES {
            if let Some(old) = cache.order.pop_front() {
                cache.pages.remove(&old);
            } else {
                break;
            }
        }
        cache.order.push_back(key.clone());
        let request = Arc::new(());
        let loading = PdfPageState::Loading(request.clone());
        cache.pages.insert(key.clone(), loading.clone());
        let req_gen = cache.generation;
        let worker_key = key.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-pdf-render".into())
            .spawn(move || {
                {
                    let mut guard = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if !matches!(guard.pages.get(&worker_key),
                        Some(PdfPageState::Loading(active)) if Arc::ptr_eq(active, &request))
                    {
                        return;
                    }
                    if guard.generation != req_gen {
                        guard.remove_page(&worker_key);
                        drop(guard);
                        wake();
                        return;
                    }
                }
                let result = match render_pdf_page_pixels(&worker_key.0, page) {
                    Some(px) => PdfPageState::Ready(px),
                    None => PdfPageState::Failed,
                };
                let updated = pdf_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .finish_page(&worker_key, &request, result);
                if updated {
                    wake();
                }
            });
        if spawned.is_err() {
            cache.pages.insert(key, PdfPageState::Failed);
            return PdfPageState::Failed;
        }
        loading
    } else {
        let result = match render_pdf_page_pixels(path, page) {
            Some(px) => PdfPageState::Ready(px),
            None => PdfPageState::Failed,
        };
        while cache.pages.len() >= PDF_CACHE_MAX_PAGES {
            if let Some(old) = cache.order.pop_front() {
                cache.pages.remove(&old);
            } else {
                break;
            }
        }
        cache.order.push_back(key.clone());
        cache.pages.insert(key, result.clone());
        result
    }
}

fn evict_pdf_page(path: &Path, page: usize) {
    let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
    let key = (path.to_path_buf(), page);
    cache.remove_page(&key);
    if matches!(cache.counts.get(path), Some(None)) {
        cache.counts.remove(path);
    }
}

fn sync_pdf_preview(state: &DesktopState, active: Option<&ItemSummary>) {
    let Some(item) = active.filter(|it| is_pdf_ext(&it.ext)) else {
        PDF_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let Some(path) = state.viewer_original_path(item.id).filter(|p| p.is_file()) else {
        PDF_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        return;
    };
    let current_page = PDF_PREVIEW.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(sess) = guard.as_ref()
            && sess.item_id == item.id
            && sess.path == path
        {
            sess.current_page
        } else {
            let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.generation = cache.generation.wrapping_add(1);
            drop(cache);
            *guard = Some(PdfPreviewSession {
                item_id: item.id,
                path: path.clone(),
                page_count: None,
                count_loaded: false,
                current_page: 1,
                pages: HashMap::new(),
                order: std::collections::VecDeque::new(),
            });
            1
        }
    });

    let (count_loaded, page_count) = {
        let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = cache.counts.get(&path) {
            (true, *count)
        } else if let Some(wake) = state.waker.clone() {
            if cache.counts.len() >= 64 {
                cache.counts.clear();
            }
            let worker_path = path.clone();
            std::thread::Builder::new()
                .name("suzaku-pdf-count".into())
                .spawn(move || {
                    let count = phoenix_media::decode::inspect_pdf_page_count(&worker_path);
                    let mut guard = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
                    guard.counts.insert(worker_path, count);
                    drop(guard);
                    wake();
                })
                .ok();
            (false, None)
        } else {
            let count = phoenix_media::decode::inspect_pdf_page_count(&path);
            cache.counts.insert(path.clone(), count);
            (true, count)
        }
    };
    let page_state = ensure_pdf_page_requested(&path, current_page, state.waker.clone());
    PDF_PREVIEW.with(|slot| {
        if let Some(sess) = slot.borrow_mut().as_mut()
            && sess.item_id == item.id
            && sess.path == path
        {
            sess.count_loaded = count_loaded;
            sess.page_count = page_count;
            if !sess.pages.contains_key(&current_page) {
                if sess.order.len() >= PDF_CACHE_MAX_PAGES
                    && let Some(old) = sess.order.pop_front()
                {
                    sess.pages.remove(&old);
                }
                sess.order.push_back(current_page);
            }
            sess.pages.insert(current_page, page_state);
        }
    });
}

fn step_pdf_page(state: &DesktopState, delta: isize) {
    let wake = state.waker.clone();
    PDF_PREVIEW.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            return;
        };
        let max_page = sess.page_count.unwrap_or(1).max(1);
        let next = (sess.current_page as isize + delta).clamp(1, max_page as isize) as usize;
        if next != sess.current_page {
            sess.current_page = next;
            let page_state = ensure_pdf_page_requested(&sess.path, next, wake);
            if !sess.pages.contains_key(&next) {
                if sess.order.len() >= PDF_CACHE_MAX_PAGES
                    && let Some(old) = sess.order.pop_front()
                {
                    sess.pages.remove(&old);
                }
                sess.order.push_back(next);
            }
            sess.pages.insert(next, page_state);
        }
    });
}

fn retry_pdf_page(state: &DesktopState) {
    let wake = state.waker.clone();
    PDF_PREVIEW.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            return;
        };
        let cur = sess.current_page;
        evict_pdf_page(&sess.path, cur);
        if sess.page_count.is_none() {
            sess.count_loaded = false;
        }
        let page_state = ensure_pdf_page_requested(&sess.path, cur, wake);
        sess.pages.insert(cur, page_state);
    });
}

fn sync_native_video_player(state: &DesktopState, active: Option<&ItemSummary>) {
    sync_animated_session(state, active);
    sync_pdf_preview(state, active);
    sync_font_preview(state, active);
    sync_model3d_preview(state, active);
    sync_ab_item(active.filter(|it| is_playable_media(it)).map(|it| it.id));
    // Stop audio immediately in Compare mode (which renders side-by-side stills, not `El::video`),
    // when viewing non-playable items, or while switching to a clip whose path is still resolving!
    if state.viewer_compare_item.is_some() {
        stop_video_player();
        return;
    }
    let Some(item) = active.filter(|it| is_playable_media(it)) else {
        stop_video_player();
        return;
    };
    // Never decode the same clip twice: the viewer owns playback while it is open.
    crate::inspector::stop_inspector_video_player();
    let Some(waker) = state.waker.clone() else {
        return;
    };
    let Some(path) = state.viewer_original_path(item.id).filter(|p| p.is_file()) else {
        stop_video_player();
        return;
    };
    let reused = NATIVE_PLAYER.with(|slot| {
        let mut guard = slot.borrow_mut();
        let reuse = guard
            .as_ref()
            .is_some_and(|s| s.item_id == item.id && s.path == path);
        if reuse {
            return true;
        }
        if let Some(old) = guard.take() {
            player_ui::note_session(&old);
            old.player.pause();
        }
        let player = Player::file(&path);
        player.set_waker(waker);
        let looping = state.prefs.video_looping;
        let muted = effective_video_mute(&state.prefs);
        let volume = state.prefs.video_volume.clamp(0.0, 1.0);
        let rate = clamp_rate(state.prefs.video_rate);
        player.set_looping(looping);
        player.set_muted(muted);
        player.set_volume(volume);
        if (rate - 1.0).abs() > 0.001 {
            player.set_rate(rate);
        }
        // Pick up where the clip was left (a few seconds in or more, never near the end).
        let resumed = player_ui::apply_resume(&player, &path);
        // Preferences → Preview → Autoplay: off opens the clip paused on its first frame.
        if state.prefs.preview.video_autoplay {
            player.play();
        }
        player_ui::note_resumed(item.id, resumed);
        *guard = Some(NativeVideoSession {
            item_id: item.id,
            path,
            player,
            muted,
            volume,
            rate,
            looping,
            ever_ready: false,
        });
        false
    });
    if !reused && state.prefs.preview.video_autoplay {
        // Auto-playing clips start with the video overlay hidden until pointer movement.
        AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.set(Some(item.id)));
    } else if !reused {
        AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.set(None));
    }
    if reused {
        apply_prefs_to_native(state);
    }
}

/// Stops and releases the active native video player (called when leaving the viewer or switching
/// away from a video so audio stops immediately) and resets transient seek/pointer thread-locals.
pub fn stop_video_player() {
    NATIVE_PLAYER.with(|slot| {
        if let Some(old) = slot.borrow_mut().take() {
            player_ui::note_session(&old);
            old.player.pause();
        }
    });
    SCRUB_DRAG.with(|c| c.set(None));
    SCRUB_DRAG_MOVED.with(|c| c.set(false));
    LAST_FAST_SEEK.with(|c| c.set(None));
    PENDING_SEEK_TARGET.with(|c| c.set(None));
    LAST_VIDEO_POINTER_POS.with(|c| c.set(None));
    AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.set(None));
}

/// True when the viewer's active item is a video.
pub fn active_is_video(state: &DesktopState) -> bool {
    active_summary(state).is_some_and(|it| it.kind == MediaKind::Video)
}

/// Live transport snapshot of one clip, read from the native player when it is attached and
/// healthy, otherwise from the fallback [`PlaybackState`] plus the persisted prefs.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Transport {
    native: bool,
    playing: bool,
    seeking: bool,
    pos_ms: u64,
    dur_ms: u64,
    muted: bool,
    volume: f32,
    rate: f32,
    looping: bool,
}

fn transport_for(state: &DesktopState, item: &ItemSummary) -> Transport {
    let id = item.id;
    let fallback_dur = item.duration_ms.unwrap_or(0);
    let native = NATIVE_PLAYER.with(|slot| {
        let guard = slot.borrow();
        let sess = guard
            .as_ref()
            .filter(|s| s.item_id == id && !matches!(s.player.state(), PlayerState::Failed(_)))?;
        let dur_ms = sess
            .player
            .duration()
            .filter(|d| d.is_finite() && *d > 0.0)
            .map_or(fallback_dur, |d| (d * 1000.0).round() as u64);
        let cur_ms = (sess.player.time().max(0.0) * 1000.0).round() as u64;
        Some(Transport {
            native: true,
            playing: sess.player.is_playing(),
            seeking: sess.player.is_seeking(),
            pos_ms: if dur_ms > 0 {
                cur_ms.min(dur_ms)
            } else {
                cur_ms
            },
            dur_ms,
            muted: sess.muted,
            volume: sess.volume,
            rate: sess.rate,
            looping: sess.looping,
        })
    });
    native.unwrap_or_else(|| {
        let pb = playback_state_for(item);
        Transport {
            native: false,
            playing: pb.playing,
            seeking: false,
            pos_ms: pb.position_ms,
            dur_ms: fallback_dur,
            muted: effective_video_mute(&state.prefs),
            volume: state.prefs.video_volume.clamp(0.0, 1.0),
            rate: clamp_rate(state.prefs.video_rate),
            looping: state.prefs.video_looping,
        }
    })
}

/// Where the viewer's clip `item` is playing now, in milliseconds (for pinning a comment there).
pub(crate) fn video_position_ms(state: &DesktopState, item: &ItemSummary) -> u64 {
    transport_for(state, item).pos_ms
}

/// Seeks the viewer's clip `item` exactly to `ms` (a comment pin was clicked).
pub(crate) fn seek_video_to(state: &DesktopState, item: &ItemSummary, ms: u64) {
    let duration = transport_for(state, item).dur_ms;
    seek_item_to(state, item.id, duration, ms, true);
}

/// Seeks clip `id` to `ms` (clamped): `exact` lands on the precise frame, otherwise the nearest
/// keyframe (fast scrubbing). Drives the native player when attached, else the fallback session
/// and the scrub preview. Returns the settled position.
fn seek_item_to(state: &DesktopState, id: ItemId, duration_ms: u64, ms: u64, exact: bool) -> u64 {
    PENDING_SEEK_TARGET.with(|c| c.set(None));
    let native = NATIVE_PLAYER.with(|slot| {
        let guard = slot.borrow();
        let sess = guard
            .as_ref()
            .filter(|s| s.item_id == id && !matches!(s.player.state(), PlayerState::Failed(_)))?;
        let dur_s = sess
            .player
            .duration()
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(duration_ms as f64 / 1000.0);
        let target = (ms as f64 / 1000.0).clamp(0.0, dur_s.max(0.0));
        if exact {
            sess.player.seek(target);
        } else {
            sess.player.seek_fast(target);
        }
        Some((target * 1000.0).round() as u64)
    });
    native.unwrap_or_else(|| {
        let mut settled = 0;
        with_playback(id, duration_ms, |pb| settled = pb.scrub_to(ms));
        let frac = if duration_ms > 0 {
            (settled as f32 / duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        state.scrub.viewer_set_fraction(id, frac);
        settled
    })
}

/// Seeks the active video forward or backward by `delta_ms` (VLC jumps: `±3s` Shift+arrows,
/// `±5s` arrows, `±10s` Alt+arrows / J, `±30s` Ctrl+arrows), updating the native player or
/// the fallback transport and posting a timecode toast.
pub fn seek_active_video_by(state: &mut DesktopState, delta_ms: i64) -> bool {
    let Some(item) = active_summary(state).filter(|it| is_playable_media(it)) else {
        return false;
    };
    let id = item.id;
    let t = transport_for(state, item);
    let base_pos = PENDING_SEEK_TARGET.with(|cell| {
        cell.get()
            .filter(|(pid, _, at)| {
                *pid == id && t.seeking && at.elapsed() < std::time::Duration::from_millis(500)
            })
            .map_or(t.pos_ms, |(_, ms, _)| ms)
    });
    let target = if delta_ms < 0 {
        base_pos.saturating_sub(delta_ms.unsigned_abs())
    } else {
        base_pos.saturating_add(delta_ms as u64)
    };
    let target = if t.dur_ms > 0 {
        target.min(t.dur_ms)
    } else {
        target
    };
    let pos_ms = seek_item_to(state, id, t.dur_ms, target, true);
    PENDING_SEEK_TARGET.with(|cell| cell.set(Some((id, pos_ms, std::time::Instant::now()))));
    let sign = if delta_ms < 0 { "−" } else { "+" };
    let secs = delta_ms.unsigned_abs() / 1000;
    state.status_toast_filter = None;
    state.status_toast = Some(format!(
        "{sign}{secs}s · {} / {}",
        format_timecode(pos_ms),
        format_timecode(t.dur_ms)
    ));
    true
}

/// Sets the persisted player mute. Unmuting also lifts Global Mute (so the unmute is heard at
/// once) and restores an audible volume; the change reaches the live player immediately.
pub fn set_video_muted(state: &mut DesktopState, muted: bool) {
    state.prefs.video_muted = muted;
    if !muted {
        state.prefs.video_global_mute = false;
        if state.prefs.video_volume <= 0.01 {
            state.prefs.video_volume = 0.75;
        }
    }
    state.save_prefs();
    apply_prefs_to_native(state);
    crate::inspector::apply_inspector_video_prefs(state);
}

/// Sets the persisted player volume (`0.0..=1.0`); dragging to zero mutes, raising it unmutes.
/// `persist` writes the prefs file (on release, not on every drag step).
pub fn set_video_volume(state: &mut DesktopState, volume: f32, persist: bool) {
    let v = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        state.prefs.video_volume
    };
    state.prefs.video_volume = v;
    state.prefs.video_muted = v <= 0.01;
    if v > 0.01 {
        state.prefs.video_global_mute = false;
    }
    if persist {
        state.save_prefs();
    }
    apply_prefs_to_native(state);
    crate::inspector::apply_inspector_video_prefs(state);
}

/// Toggles mute on the currently open video (`M` shortcut & mute button); persisted.
pub fn toggle_active_video_mute(state: &mut DesktopState) -> bool {
    if !active_is_video(state) {
        return false;
    }
    let next = !effective_video_mute(&state.prefs);
    set_video_muted(state, next);
    let id = state.selected_item;
    if let (Some(id), Some(item)) = (id, active_summary(state)) {
        let duration = item.duration_ms.unwrap_or(0);
        with_playback(id, duration, |p| p.set_muted(next));
    }
    state.status_toast_filter = None;
    state.status_toast = Some(if next {
        "Video muted".to_string()
    } else {
        "Video unmuted".to_string()
    });
    true
}

/// Nudges the active video's volume by `delta` (`↑` / `↓`), with a percentage toast.
pub fn nudge_active_video_volume(state: &mut DesktopState, delta: f32) -> bool {
    if !active_is_video(state) {
        return false;
    }
    if effective_video_mute(&state.prefs) && delta < 0.0 {
        // Lowering while muted adjusts the remembered level and stays muted.
        state.prefs.video_volume = (state.prefs.video_volume + delta).clamp(0.0, 1.0);
        state.save_prefs();
        apply_prefs_to_native(state);
    } else {
        set_video_volume(state, state.prefs.video_volume + delta, true);
    }
    state.status_toast_filter = None;
    state.status_toast = Some(format!("Volume {:.0}%", state.prefs.video_volume * 100.0));
    true
}

/// Sets the active video's playback rate (clamped to `0.1×..=4×`), persists it as
/// `prefs.video_rate` and toasts `Speed 0.25×`.
pub fn set_active_video_rate(state: &mut DesktopState, rate: f32) -> bool {
    let Some(item) = active_summary(state).filter(|it| it.kind == MediaKind::Video) else {
        return false;
    };
    let id = item.id;
    let duration = item.duration_ms.unwrap_or(0);
    let rate = clamp_rate(rate);
    state.prefs.video_rate = rate;
    state.save_prefs();
    apply_prefs_to_native(state);
    with_playback(id, duration, |p| {
        p.set_rate(rate);
    });
    state.status_toast_filter = None;
    state.status_toast = Some(format!("Speed {}", format_rate(rate)));
    true
}

/// Walks the active video's speed one rung along [`SPEED_LADDER`] (`dir < 0` slower, `> 0`
/// faster, `0` back to `1×`).
pub fn step_active_video_rate(state: &mut DesktopState, dir: i32) -> bool {
    let next = speed_step(state.prefs.video_rate, dir);
    set_active_video_rate(state, next)
}

/// Toggles whole-clip looping on the active video (persisted).
pub fn toggle_active_video_looping(state: &mut DesktopState) -> bool {
    if !active_is_video(state) {
        return false;
    }
    state.prefs.video_looping = !state.prefs.video_looping;
    state.save_prefs();
    apply_prefs_to_native(state);
    true
}

/// Advances the active video's A–B section repeat: Set A → Set B (looping A–B) → Cleared.
pub fn cycle_active_video_ab_loop(state: &mut DesktopState) -> bool {
    let Some(item) = active_summary(state).filter(|it| it.kind == MediaKind::Video) else {
        return false;
    };
    let id = item.id;
    let t = transport_for(state, item);
    let current = ab_loop_for(id);
    let next = current.cycle(t.pos_ms);
    state.status_toast_filter = None;
    if next == current {
        state.status_toast = Some("A–B repeat needs at least 0.2s after A".to_string());
        return true;
    }
    set_ab_loop(id, next);
    state.status_toast = Some(match next {
        AbLoop::Off => "Cleared A–B repeat".to_string(),
        AbLoop::A { a_ms } => format!("Set A at {} — press again for B", format_timecode(a_ms)),
        AbLoop::Looping { a_ms, b_ms } => format!(
            "Set B · Looping A–B {}–{}",
            format_timecode(a_ms),
            format_timecode(b_ms)
        ),
    });
    true
}

/// Clears the active video's A–B section repeat.
#[cfg(test)]
pub fn clear_active_video_ab_loop(state: &mut DesktopState) -> bool {
    if !active_is_video(state) {
        return false;
    }
    AB_LOOP.with(|cell| cell.set(None));
    state.status_toast_filter = None;
    state.status_toast = Some("Cleared A–B repeat".to_string());
    true
}

/// What a key does while a video is the active viewer item (VLC / mpv conventions).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VideoKeyAction {
    /// Relative seek in milliseconds.
    Seek(i64),
    /// Frame step (`±1`).
    Frame(i32),
    /// Speed ladder step (`-1` slower, `+1` faster).
    RateStep(i32),
    /// Speed back to `1×`.
    RateReset,
    /// Cycle the A–B section repeat.
    AbCycle,
    TogglePlay,
    Play,
    Pause,
    /// Pause and return to the start.
    Stop,
    ToggleMute,
    /// Volume change (`±0.1`).
    Volume(f32),
    NextItem,
    PrevItem,
}

/// Maps a key to a [`VideoKeyAction`]; `None` leaves the key to the caller. `arrow_seek` is
/// `prefs.video_arrow_seek`: on, plain `←` / `→` seek ±5 s and `↑` / `↓` change volume; off, plain
/// arrows are left for item navigation. Modified arrows always seek (Ctrl ±30 s > Alt ±10 s >
/// Shift ±3 s), and `N` / `P` / Page Down / Page Up always change item.
pub fn video_key_action(event: &rune::KeyEvent, arrow_seek: bool) -> Option<VideoKeyAction> {
    use VideoKeyAction as A;
    use rune::{Key, MediaKey};
    let m = event.mods;
    let arrow = |dir: i64| -> Option<VideoKeyAction> {
        if m.ctrl || m.cmd {
            Some(A::Seek(dir * 30_000))
        } else if m.alt {
            Some(A::Seek(dir * 10_000))
        } else if m.shift {
            Some(A::Seek(dir * 3_000))
        } else if arrow_seek {
            Some(A::Seek(dir * 5_000))
        } else {
            None
        }
    };
    match &event.key {
        Key::Left => arrow(-1),
        Key::Right => arrow(1),
        Key::Up if arrow_seek && !(m.ctrl || m.cmd || m.alt) => Some(A::Volume(0.1)),
        Key::Down if arrow_seek && !(m.ctrl || m.cmd || m.alt) => Some(A::Volume(-0.1)),
        Key::PageDown => Some(A::NextItem),
        Key::PageUp => Some(A::PrevItem),
        Key::Backspace if !(m.ctrl || m.cmd || m.alt) => Some(A::RateReset),
        Key::Media(media) => match media {
            MediaKey::PlayPause => Some(A::TogglePlay),
            MediaKey::Play => Some(A::Play),
            MediaKey::Pause => Some(A::Pause),
            MediaKey::Stop => Some(A::Stop),
            MediaKey::Next => Some(A::NextItem),
            MediaKey::Previous => Some(A::PrevItem),
            MediaKey::FastForward => Some(A::Seek(10_000)),
            MediaKey::Rewind => Some(A::Seek(-10_000)),
            _ => None,
        },
        Key::Text(t) if !(m.ctrl || m.cmd || m.alt) => {
            let lower = t.to_ascii_lowercase();
            match lower.as_str() {
                "l" if m.shift => Some(A::AbCycle),
                "b" => Some(A::AbCycle),
                "j" => Some(A::Seek(-10_000)),
                "," | "<" => Some(A::Frame(-1)),
                "." | ">" | "e" => Some(A::Frame(1)),
                "[" | "{" => Some(A::RateStep(-1)),
                "]" | "}" => Some(A::RateStep(1)),
                "=" => Some(A::RateReset),
                "n" => Some(A::NextItem),
                "p" => Some(A::PrevItem),
                "m" => Some(A::ToggleMute),
                "k" | " " => Some(A::TogglePlay),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Ask the same decoders used for playback when Settings or Actions checks a binding.
/// Reserve optional arrow controls even when the current preference turns them off.
pub(crate) fn video_chord(chord: &crate::state::KeyChord) -> bool {
    use rune::{Key, KeyEvent, Mods};
    let key = match chord.key.as_str() {
        "Left" => Key::Left,
        "Right" => Key::Right,
        "Up" => Key::Up,
        "Down" => Key::Down,
        "PageUp" => Key::PageUp,
        "PageDown" => Key::PageDown,
        "Backspace" => Key::Backspace,
        "Space" => Key::Text(" ".into()),
        k if k.chars().count() == 1 => Key::Text(k.into()),
        _ => return false,
    };
    let event = KeyEvent {
        key,
        mods: Mods {
            ctrl: chord.ctrl,
            alt: chord.alt,
            shift: chord.shift,
            ..Mods::default()
        },
    };
    video_key_action(&event, true).is_some() || player_ui::extra_key(&event).is_some()
}

/// Applies a VLC-style video shortcut when the viewer's active item is a video. Returns `true`
/// when the key was consumed. Pure state logic (no window context): see [`handle_viewer_key`]
/// for the window entry point.
pub fn handle_video_key(state: &mut DesktopState, event: &rune::KeyEvent) -> bool {
    if !active_is_video(state) {
        return false;
    }
    let Some(action) = video_key_action(event, state.prefs.video_arrow_seek) else {
        return false;
    };
    match action {
        VideoKeyAction::Seek(ms) => seek_active_video_by(state, ms),
        VideoKeyAction::Frame(n) => step_active_video_frame(state, n),
        VideoKeyAction::RateStep(dir) => step_active_video_rate(state, dir),
        VideoKeyAction::RateReset => set_active_video_rate(state, 1.0),
        VideoKeyAction::AbCycle => cycle_active_video_ab_loop(state),
        VideoKeyAction::TogglePlay => toggle_active_video_playback(state),
        VideoKeyAction::Play => set_active_video_playing(state, true),
        VideoKeyAction::Pause => set_active_video_playing(state, false),
        VideoKeyAction::Stop => {
            set_active_video_playing(state, false);
            if let Some(item) = active_summary(state) {
                let (id, dur) = (item.id, item.duration_ms.unwrap_or(0));
                seek_item_to(state, id, dur, 0, true);
            }
            true
        }
        VideoKeyAction::ToggleMute => toggle_active_video_mute(state),
        VideoKeyAction::Volume(d) => nudge_active_video_volume(state, d),
        VideoKeyAction::NextItem => {
            state.select_next_item();
            true
        }
        VideoKeyAction::PrevItem => {
            state.select_prev_item();
            true
        }
    }
}

/// Whether the focused element is a text field (the inspector's note / tag / URL / name
/// fields and friends), which keep their keys.
fn focus_is_text_field(focused: Option<&str>) -> bool {
    focused.is_some_and(|k| {
        crate::is_text_field_key(k)
            || k.ends_with("-input")
            || k.ends_with("-edit")
            || k.ends_with("-field")
    })
}

/// Space is a playback command even when a transport button or the filmstrip has
/// focus. Rune would otherwise activate that control before the window key handler.
pub fn capture_player_space(state: &mut DesktopState, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if !matches!(&event.key, rune::Key::Text(t) if t == " ")
        || event.mods != rune::Mods::default()
        || !state.matches_shortcut(crate::state::ShortcutAction::OpenViewer, event)
        || tx.text_focused()
        || focus_is_text_field(tx.focused())
        || state.lock.locked
        || state.library_preparing.is_some()
        || state.dialog.is_some()
        || state.pairing_modal_open
        || state.smart_folder_editor_open
        || state.popup.is_some()
        || state.detached_popup.is_some()
        || state.capturing_shortcut.is_some()
        || !state.open_overlays().is_empty()
    {
        return false;
    }
    let pane = state.viewer_pane_open && tx.focus_within("viewer-pane");
    if !state.viewer_open && !pane {
        if tx.focus_within("inspector-video-bar")
            && let Some(id) = state.selected_item
        {
            if !tx.key_repeat() {
                crate::inspector::toggle_inspector_video_playback(state, id);
            }
            return true;
        }
        return false;
    }
    player_space(state, tx)
}

fn player_space(state: &mut DesktopState, tx: &mut Tx) -> bool {
    if state.viewer_compare_item.is_some() || !active_is_video(state) {
        return false;
    }
    if !tx.key_repeat() {
        player_ui::picture_double_pressed();
        toggle_active_video_playback(state);
        tx.wake_after(VIDEO_WAKE_INTERVAL);
    }
    true
}

fn detached_player_space(state: &mut DesktopState, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    state.viewer_detached
        && !state.lock.locked
        && state.detached_popup.is_none()
        && state.dialog.is_none()
        && state.matches_shortcut(crate::state::ShortcutAction::OpenViewer, event)
        && !tx.text_focused()
        && !focus_is_text_field(tx.focused())
        && matches!(&event.key, rune::Key::Text(t) if t == " ")
        && event.mods == rune::Mods::default()
        && player_space(state, tx)
}

/// Window-level entry for video shortcuts: leaves keys to a focused text field, otherwise runs
/// [`handle_video_key`] and keeps the poll waking while the clip plays. The detached viewer
/// calls it first in its `on_key`; the main window should call it only while the lightbox is
/// open (`state.viewer_open`), so a docked or detached clip never takes the grid's keys.
/// Returns `true` when the key was consumed.
pub fn handle_viewer_key(state: &mut DesktopState, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if focus_is_text_field(tx.focused()) {
        return false;
    }
    if matches!(event.key, rune::Key::Delete) {
        if state.trash_view {
            state.status_toast = Some("Use Restore, or Empty Trash to delete permanently".into());
        } else if let Some(id) = state.selected_item {
            remove_from_viewer(state, id, tx);
        }
        return true;
    }
    if matches!(event.key, rune::Key::Enter)
        && event.mods == rune::Mods::default()
        && active_is_bookmark(state)
        && let Some(id) = state.selected_item
    {
        crate::bookmark_preview::open_bookmark_in_browser(state, tx, id);
        return true;
    }
    if matches!(&event.key, rune::Key::Text(t) if t == " ")
        && !state.matches_shortcut(crate::state::ShortcutAction::OpenViewer, event)
    {
        return false;
    }
    // Preserve earlier custom bindings and swaps (e.g. Inspector on V) in both windows.
    // Unmodified, grid-only defaults such as Quick Move still leave M to the player.
    if state
        .prefs
        .shortcuts
        .values()
        .any(|chord| chord.matches(event))
    {
        return false;
    }
    if player_ui::handle_key(state, event, tx) || handle_video_key(state, event) {
        if video_wake_interval(state).is_some() {
            tx.wake_after(VIDEO_WAKE_INTERVAL);
        }
        return true;
    }
    false
}

/// [`VIDEO_WAKE_INTERVAL`] while the active video plays or seeks (so the poll keeps the
/// timeline and A–B repeat moving at 30 Hz), the frame delay while an animated image (GIF/APNG)
/// plays, or the remaining idle-fade wait while controls are awake over a paused hidden-chrome
/// video, otherwise `None`.
pub fn video_wake_interval(state: &DesktopState) -> Option<std::time::Duration> {
    if !state.any_viewer_open() {
        return None;
    }
    let item = active_summary(state)?;
    if is_animated_image_item(item) {
        return animated_wake_interval(item.id, state.viewer_clock_s);
    }
    if item.kind != MediaKind::Video {
        return None;
    }
    let t = transport_for(state, item);
    if t.playing || t.seeking {
        return Some(VIDEO_WAKE_INTERVAL);
    }
    if state.viewer_chrome_hidden {
        let elapsed = (state.viewer_clock_s - state.last_viewer_pointer_move_s).max(0.0);
        if elapsed < VIDEO_IDLE_FADE_S {
            let remaining = (VIDEO_IDLE_FADE_S - elapsed + 0.05).max(0.05);
            return Some(std::time::Duration::from_secs_f64(remaining));
        }
    }
    None
}

/// Plays (`true`) or pauses (`false`) the active video.
pub fn set_active_video_playing(state: &mut DesktopState, play: bool) -> bool {
    let Some(item) = active_summary(state).filter(|it| it.kind == MediaKind::Video) else {
        return false;
    };
    let t = transport_for(state, item);
    if t.playing != play {
        toggle_active_video_playback(state);
    }
    true
}

/// Toggles Play/Pause on the currently open video (Space / K shortcut & stage click).
pub fn toggle_active_video_playback(state: &mut DesktopState) -> bool {
    if let Some(item) = active_summary(state)
        && is_animated_image_item(item)
    {
        return toggle_animated_play(state.viewer_clock_s);
    }
    let Some(item) = active_summary(state).filter(|it| is_playable_media(it)) else {
        return false;
    };
    let id = item.id;
    let duration = item.duration_ms.unwrap_or(0);
    let native_now_playing = NATIVE_PLAYER.with(|slot| {
        let guard = slot.borrow();
        let sess = guard.as_ref().filter(|s| s.item_id == id)?;
        if matches!(sess.player.state(), PlayerState::Failed(_)) {
            return None;
        }
        if sess.player.is_playing() {
            sess.player.pause();
            Some(false)
        } else {
            sess.player.play();
            Some(true)
        }
    });
    let now_playing = match native_now_playing {
        Some(playing) => playing,
        None => {
            with_playback(id, duration, |playback| {
                playback.toggle();
            });
            let playing =
                PLAYBACK.with(|sessions| sessions.borrow().get(&id).is_some_and(|p| p.playing));
            state.scrub.set_playing(playing);
            playing
        }
    };
    if now_playing {
        // Unpausing hides the video overlay immediately; pointer movement reveals it again and
        // fades it out after `VIDEO_IDLE_FADE_S`.
        AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.set(None));
        state.last_viewer_pointer_move_s = state.viewer_clock_s - VIDEO_IDLE_FADE_S - 1.0;
        player_ui::with_ui(|u| u.menu = None);
    } else {
        AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.set(None));
        if !state.viewer_chrome_hidden {
            state.last_viewer_pointer_move_s = state.viewer_clock_s;
        }
    }
    true
}

/// The transport snapshot to render for `item`: the live session when one exists, otherwise a
/// paused clip at the start.
pub fn playback_state_for(item: &ItemSummary) -> PlaybackState {
    let duration = item.duration_ms.unwrap_or(0);
    PLAYBACK.with(|playback| {
        playback
            .borrow()
            .get(&item.id)
            .copied()
            .unwrap_or_else(|| PlaybackState::for_duration(duration))
    })
}

/// Applies `update` to the transport for `item`, creating a resting session on first use.
fn with_playback(item: ItemId, duration_ms: u64, update: impl FnOnce(&mut PlaybackState)) {
    PLAYBACK.with(|playback| {
        let mut sessions = playback.borrow_mut();
        let state = sessions
            .entry(item)
            .or_insert_with(|| PlaybackState::for_duration(duration_ms));
        // A summary refreshed with a new duration (or a reused item id) resets stale state.
        if state.duration_ms != duration_ms {
            *state = PlaybackState::for_duration(duration_ms);
        }
        update(state);
    });
}

/// Clears every in-process playback session and pan anchor (a fresh viewer session, or test
/// isolation).
#[cfg(test)]
pub fn reset_playback_sessions() {
    PLAYBACK.with(|playback| playback.borrow_mut().clear());
    stop_video_player();
    PAN_ANCHOR.with(|anchor| anchor.set(None));
    AB_LOOP.with(|cell| cell.set(None));
    SCRUB_DRAG.with(|cell| cell.set(None));
    SCRUB_DRAG_MOVED.with(|cell| cell.set(false));
    LAST_FAST_SEEK.with(|cell| cell.set(None));
    PENDING_SEEK_TARGET.with(|cell| cell.set(None));
    LAST_VIDEO_POINTER_POS.with(|cell| cell.set(None));
    AUTOPLAY_OVERLAY_HIDDEN.with(|cell| cell.set(None));
    TIMELINE_HOVER.with(|cell| cell.set(false));
}

/// `mm:ss` / `h:mm:ss` timecode for the transport capsule.
pub fn format_timecode(ms: u64) -> String {
    let total_seconds = ms / 1_000;
    let seconds = total_seconds % 60;
    let minutes = (total_seconds / 60) % 60;
    let hours = total_seconds / 3_600;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

// ---------------------------------------------------------------------------
// Colours
// ---------------------------------------------------------------------------

/// Viewer-local colours: the canvas stays dark in both themes, so the chrome keeps its own
/// translucent-light tokens instead of following `theme.border`/`theme.surface`.
#[derive(Debug, Clone, Copy)]
struct ViewerColors {
    cell: Color,
    hair: Color,
    hover: Color,
    track: Color,
    on_scrim: Color,
    text_secondary: Color,
    shadow: Color,
}

impl ViewerColors {
    /// Always dark-room tokens so light-mode windows never paint dark ink onto the dark canvas.
    fn dark_room() -> Self {
        Self {
            cell: rgba(30, 30, 35, 1.0),
            hair: rgba(255, 255, 255, 0.08),
            hover: rgba(255, 255, 255, 0.12),
            track: rgba(255, 255, 255, 0.24),
            on_scrim: rgba(255, 255, 255, 1.0),
            text_secondary: rgba(174, 174, 185, 1.0),
            shadow: rgba(0, 0, 0, 0.40),
        }
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

/// Steps the active video by `frames` (`+1` next frame, `-1` previous frame), pausing playback.
pub fn step_active_video_frame(state: &mut DesktopState, frames: i32) -> bool {
    let Some(item) = active_summary(state).filter(|it| it.kind == MediaKind::Video) else {
        return false;
    };
    let id = item.id;
    let did_native = NATIVE_PLAYER.with(|slot| {
        let guard = slot.borrow();
        if let Some(sess) = guard
            .as_ref()
            .filter(|s| s.item_id == id && !matches!(s.player.state(), PlayerState::Failed(_)))
        {
            sess.player.step(frames);
            return true;
        }
        false
    });
    if !did_native {
        let duration = item.duration_ms.unwrap_or(0);
        let mut pos = 0u64;
        with_playback(id, duration, |p| {
            let next =
                (p.position_ms as i64 + i64::from(frames) * 33).clamp(0, duration as i64) as u64;
            p.playing = false;
            p.position_ms = next;
            pos = p.position_ms;
        });
        state.scrub.set_playing(false);
        state.status_toast_filter = None;
        state.status_toast = Some(if frames > 0 {
            format!(
                "Step +{frames} frame · {} / {}",
                format_timecode(pos),
                format_timecode(duration)
            )
        } else {
            format!(
                "Step {frames} frame · {} / {}",
                format_timecode(pos),
                format_timecode(duration)
            )
        });
        return true;
    }
    state.status_toast_filter = None;
    state.status_toast = Some(if frames > 0 {
        format!("Step +{frames} frame")
    } else {
        format!("Step {frames} frame")
    });
    true
}

/// Opens (or focuses) the detached Viewer as a shared-state secondary OS window so it can be
/// dragged onto another monitor while staying live-synced with the main library window.
pub fn open_detached_viewer(state: &mut DesktopState, tx: &mut Tx) {
    if state.viewer_detached
        && let Some(handle) = &state.detached_viewer_handle
    {
        handle.focus();
        return;
    }
    // Close the main window's full-screen overlay so Screen 1 returns to browsing while Screen 2
    // hosts the detached Viewer.
    if state.viewer_open {
        state.viewer_open = false;
        state.viewer_fullscreen = false;
        crate::window_pin::set_full_screen(tx, false);
    }
    state.viewer_tap = Default::default();
    state.viewer_detached = true;
    state.detached_viewer_fullscreen = false;
    let spec = rune::SharedWindowSpec::new(
        crate::popup::DETACHED,
        "Suzaku Viewer",
        (1120.0, 780.0),
        detached_viewer_view,
    )
    .min_size((560.0, 400.0))
    .titlebar(rune::Titlebar::new(TOP_BAR_HEIGHT))
    .color_scheme(rune::ColorScheme::Dark)
    .on_key_capture(detached_player_space)
    .on_key(detached_viewer_on_key)
    .poll(detached_viewer_poll)
    .on_focus(|s: &mut DesktopState, focused, _tx| {
        if !focused {
            s.detached_popup = None;
        }
    })
    .on_close(|s: &mut DesktopState, _tx: &mut Tx| {
        s.detached_popup = None;
        s.viewer_detached = false;
        s.detached_viewer_fullscreen = false;
        s.detached_filmstrip_revealed = None;
        s.viewer_video_hovering = false;
        s.detached_viewer_handle = None;
        clear_detached_viewer_edit(s);
        if !s.any_viewer_open() {
            stop_video_player();
            edit::clear_grayscale_cache();
            clear_font_preview_cache();
            s.reset_viewer_model3d_state();
        }
    });
    let handle = tx.open_shared_window(spec);
    state.detached_viewer_handle = Some(handle);
    state.status_toast_filter = None;
    state.status_toast = Some("Viewer detached to separate window".to_string());
}

/// Clears transient viewer editing modes when closing the detached viewer window unless the
/// lightbox viewer is still open (docked pane has no edit chrome).
fn clear_detached_viewer_edit(state: &mut DesktopState) {
    if !state.viewer_open {
        state.viewer_edit.eyedropper = false;
        state.viewer_edit.menu = None;
    }
}

/// Closes the detached Viewer window if open.
pub fn close_detached_viewer(state: &mut DesktopState) {
    state.viewer_tap = Default::default();
    state.detached_popup = None;
    state.viewer_detached = false;
    state.detached_viewer_fullscreen = false;
    state.detached_filmstrip_revealed = None;
    state.viewer_video_hovering = false;
    clear_detached_viewer_edit(state);
    if let Some(handle) = state.detached_viewer_handle.take() {
        handle.close();
    }
    if !state.any_viewer_open() {
        stop_video_player();
        edit::clear_grayscale_cache();
        clear_font_preview_cache();
        state.reset_viewer_model3d_state();
    }
}

fn detached_viewer_poll(state: &mut DesktopState, now_s: f64, tx: &mut Tx) -> bool {
    reveal_detached_filmstrip_selection(state, tx);
    if let Some(interval) = video_wake_interval(state) {
        tx.wake_after(interval);
    }
    let fade_due = note_viewer_clock(state, now_s);
    let extras = poll_player_extras(state, now_s) | crate::funscript::poll(state, now_s);
    let tapped = tick_chrome_tap(state);
    let playing = tick_playback(state, now_s) || fade_due || extras || tapped;
    let decoded = state.poll_decode_epoch();
    let grayscale_done = state.poll_detached_grayscale_epoch();
    let font_done = state.poll_detached_font_preview_epoch();
    let model3d_done = state.poll_detached_model3d_preview_epoch();
    let bookmark_done = state.poll_detached_bookmark_preview_epoch();
    let funscript_preview_done = state.poll_detached_funscript_preview_epoch();
    let scrubbed =
        state.scrub.take_dirty(&mut state.last_scrub_epoch) | state.flush_scrub_unavailable_toast();
    let copy_image_done = crate::grid::drain_copy_image(state, tx);
    playing
        || decoded
        || grayscale_done
        || font_done
        || model3d_done
        || bookmark_done
        || funscript_preview_done
        || scrubbed
        || copy_image_done
}

fn detached_viewer_on_key(state: &mut DesktopState, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    use crate::state::ShortcutAction as SA;
    if state.lock.locked || state.library_preparing.is_some() {
        return false;
    }
    if state.dialog.is_some() {
        if state.dialog == Some(crate::dialogs::Dialog::Shortcuts)
            && matches!(event.key, rune::Key::Escape)
        {
            state.close_dialog();
        }
        return true;
    }
    if matches!(&event.key, rune::Key::Escape) {
        if state.detached_popup.is_some() {
            return false;
        }
        if state.viewer_edit.menu.is_some() {
            state.viewer_edit.menu = None;
            return true;
        }
        if state.viewer_slideshow_menu_open {
            state.viewer_slideshow_menu_open = false;
            return true;
        }
        if player_ui::handle_key(state, event, tx) {
            return true;
        }
        if state.active_crop().is_some() {
            state.crop_cancel();
            return true;
        }
        if state.cancel_comment_drawing() {
            return true;
        }
        if state.viewer_edit.eyedropper {
            state.exit_eyedropper();
            return true;
        }
        if state.viewer_loupe_active {
            state.viewer_loupe_active = false;
            state.save_prefs();
            return true;
        }
        if state.detached_viewer_fullscreen {
            state.detached_viewer_fullscreen = false;
            crate::window_pin::set_detached_full_screen(tx, false);
            return true;
        }
        state.viewer_detached = false;
        state.viewer_video_hovering = false;
        state.detached_viewer_handle = None;
        clear_detached_viewer_edit(state);
        if !state.any_viewer_open() {
            stop_video_player();
            edit::clear_grayscale_cache();
            clear_font_preview_cache();
            state.reset_viewer_model3d_state();
        }
        tx.close_window();
        return true;
    }
    if tx.text_focused() || focus_is_text_field(tx.focused()) || state.detached_popup.is_some() {
        return false;
    }
    // The detached window has no general shortcut pass. Route ratings and the
    // keyboard sheet explicitly without forwarding unrelated keys to the grid.
    if active_is_video(state)
        && !(event.mods.ctrl || event.mods.cmd || event.mods.alt)
        && matches!(&event.key, rune::Key::Text(t) if matches!(t.as_str(), "0"|"1"|"2"|"3"|"4"|"5"|"?"))
    {
        return crate::global_shortcut(state, event);
    }
    if handle_viewer_key(state, event, tx) {
        return true;
    }
    if edit::handle_key(state, event, tx) {
        return true;
    }
    if matches!(&event.key, rune::Key::Left) && event.mods == rune::Mods::default() {
        state.select_prev_item();
        return true;
    }
    if matches!(&event.key, rune::Key::Right) && event.mods == rune::Mods::default() {
        state.select_next_item();
        return true;
    }
    if state.matches_shortcut(SA::OpenViewer, event) && active_is_video(state) {
        toggle_active_video_playback(state);
        return true;
    }
    if matches!(&event.key, rune::Key::Tab) {
        toggle_viewer_overlay(state);
        return true;
    }
    if matches!(&event.key, rune::Key::Function(11))
        || state.matches_shortcut(SA::ToggleFullscreen, event)
    {
        state.detached_viewer_fullscreen = !state.detached_viewer_fullscreen;
        crate::window_pin::set_detached_full_screen(tx, state.detached_viewer_fullscreen);
        return true;
    }
    if state.matches_shortcut(SA::ToggleLoupe, event) {
        tx.instant();
        return tx.key_repeat() || toggle_loupe(state);
    }
    if state.matches_shortcut(SA::ToggleInspector, event) {
        state.viewer_inspector_open = !state.viewer_inspector_open;
        return true;
    }
    if state.matches_shortcut(SA::ToggleFavorite, event)
        && let Some(id) = state.selected_item
    {
        let next_fav = !state
            .selected_item_detail
            .as_ref()
            .is_some_and(|d| d.favourite);
        state.apply_item_favourite(id, next_fav);
        return true;
    }
    if state.matches_shortcut(SA::ToggleTheme, event) {
        state.toggle_theme();
        return true;
    }
    false
}

/// View function for the detached secondary OS window sharing `DesktopState`.
pub fn detached_viewer_view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
    let theme =
        crate::plugins::apply_plugin_theme_overrides(state, PhoenixTheme::from_state(state));
    let mut window = viewer_view_inner(state, &theme, cx, true);
    if state.dialog == Some(crate::dialogs::Dialog::Shortcuts) {
        window = window.child(crate::dialogs::dialog_view(state, &theme, cx));
    }
    crate::window_motion(crate::popup::detached_view(window, state, &theme), cx)
}

/// Renders the docked Viewer side pane using a pre-clamped width so opening the pane on narrower
/// windows never crushes the center grid header.
#[cfg(test)]
pub fn docked_viewer_view_with_width(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
    pane_width: f32,
) -> El {
    let height = cx.window_size().1 - 2.0 * crate::theme::DOCK_INSET;
    docked_viewer_in_stage(state, theme, cx, pane_width, height)
}

#[cfg(test)]
pub(crate) fn docked_viewer_in_stage(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
    pane_width: f32,
    height: f32,
) -> El {
    let trailing = if !state.inspector_open && !state.assistant_open {
        cx.chrome_insets().trailing.max(0.0)
    } else {
        0.0
    };
    docked_viewer_in_stage_with_insets(
        state,
        theme,
        cx,
        pane_width,
        height,
        DockHeader::new(0.0, trailing),
    )
}

pub(crate) fn docked_viewer_in_stage_with_insets(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
    pane_width: f32,
    height: f32,
    dock: DockHeader,
) -> El {
    let leading = dock.leading;
    let trailing = dock.trailing;
    let viewer_theme = theme.viewer();
    let colors = ViewerColors::dark_room();
    let width = pane_width.max(280.0);
    let active = active_summary(state);
    let is_video = active.is_some_and(|it| it.kind == MediaKind::Video);
    // Only drive the native video player from the docked pane when the full lightbox/detached
    // window is not already rendering it.
    if !state.viewer_open && !state.viewer_detached {
        sync_native_video_player(state, active);
        sync_viewer_scrub(state, active);
    }
    let index = state.selected_item.and_then(|id| state.store.index_of(id));
    let total = state.store.len();
    let at_start = index.is_none_or(|i| i == 0);
    let at_end = index.is_none_or(|i| i + 1 >= total);
    let title = active
        .map(|it| it.name.clone())
        .unwrap_or_else(|| "Viewer".to_string());

    // On Windows the caption buttons can occupy half of a narrow dock.
    // Move the complete toolbar below them instead of clipping the last actions.
    let caption = if trailing > 0.0 && width - trailing < 312.0 {
        cx.chrome_insets().height
    } else {
        0.0
    };
    let stage = (
        width - 2.0 * PANE_STAGE_PAD,
        (height - caption - TOP_BAR_HEIGHT - 2.0 * PANE_STAGE_PAD).max(1.0),
    );
    let header = row()
        .key("viewer-pane-header")
        .mt(caption)
        .w_full()
        .h(TOP_BAR_HEIGHT)
        .pl(12.0 + leading.max(0.0))
        .pr(10.0
            + if caption > 0.0 {
                0.0
            } else {
                trailing.max(0.0)
            })
        .gap(ui::GAP_INLINE)
        .center_y()
        .fill(rgba(14, 15, 20, 1.0))
        .border_sides([0.0, 0.0, 1.0, 0.0], colors.hair)
        .window_drag()
        .on_secondary_press(|s: &mut DesktopState, press, tx| {
            crate::panel_dock::open_dock_menu_at(s, DockPanel::Viewer, press, tx);
        })
        .child(
            text(title)
                .key("viewer-pane-title")
                .font(TYPE_BODY_MEDIUM)
                .color(viewer_theme.glass_text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(action_button(
            "viewer-pane-prev",
            "Previous item",
            &assets::CARET_LEFT,
            false,
            &viewer_theme,
            &colors,
            move |s: &mut DesktopState, _| {
                if !at_start {
                    s.select_prev_item();
                }
            },
        ))
        .child(action_button(
            "viewer-pane-next",
            "Next item",
            &assets::CARET_RIGHT,
            false,
            &viewer_theme,
            &colors,
            move |s: &mut DesktopState, _| {
                if !at_end {
                    s.select_next_item();
                }
            },
        ))
        .child(action_button(
            "viewer-pane-loupe",
            "Loupe (Z)",
            &assets::LOUPE_MAGNIFIER,
            state.viewer_loupe_active,
            &viewer_theme,
            &colors,
            |s: &mut DesktopState, tx| {
                tx.instant();
                toggle_loupe(s);
            },
        ))
        .child(command_button(
            "viewer-pane-detach",
            "Detach to window (Shift+V)",
            &assets::WIN_RESTORE,
            &viewer_theme,
            &colors,
            |s: &mut DesktopState, tx: &mut Tx| open_detached_viewer(s, tx),
        ))
        .child(command_button(
            "viewer-pane-expand",
            "Open full viewer (Space)",
            &assets::FULLSCREEN_ENTER,
            &viewer_theme,
            &colors,
            |s: &mut DesktopState, _| {
                s.viewer_open = true;
                s.viewer_opened_by_pointer = false;
            },
        ))
        .child(dock.move_button(DockPanel::Viewer, &viewer_theme))
        .child(command_button(
            "viewer-pane-close",
            "Close viewer sidebar",
            &assets::X_MARK,
            &viewer_theme,
            &colors,
            |s: &mut DesktopState, _| {
                s.viewer_pane_open = false;
                if !s.any_viewer_open() {
                    stop_video_player();
                    edit::clear_grayscale_cache();
                    clear_font_preview_cache();
                    s.reset_viewer_model3d_state();
                }
            },
        ));

    let loupe_geom = if state.viewer_loupe_active && !is_video {
        active.and_then(|item| LoupeGeom::new(state, item, stage, (PANE_STAGE_PAD, PANE_STAGE_PAD)))
    } else {
        None
    };
    let mut body = el()
        .key("viewer-pane-stage")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(PANE_STAGE_PAD)
        .center()
        .clip_soft(0.0)
        .on_hover_change(move |_s: &mut DesktopState, over: bool, tx: &mut Tx| {
            loupe_hover_change(ViewerSurface::Pane, loupe_geom, over, tx);
        })
        .on_pointer_move_local(
            move |_s: &mut DesktopState, ev: PointerEvent, tx: &mut Tx| {
                loupe_pointer_move(
                    ViewerSurface::Pane,
                    loupe_geom,
                    (PANE_STAGE_PAD, PANE_STAGE_PAD),
                    &ev,
                    tx,
                );
            },
        )
        .on_layout_tx(move |_s: &mut DesktopState, rect: [f32; 4], tx: &mut Tx| {
            loupe_stage_layout(ViewerSurface::Pane, loupe_geom, rect, tx);
        })
        .on_wheel(move |s: &mut DesktopState, ev: WheelEvent, _tx: &mut Tx| {
            let y = ev.dy;
            if y.abs() < 0.01 {
                return false;
            }
            if s.viewer_loupe_active {
                let step = if y > 0.0 { 0.35 } else { -0.35 };
                s.prefs.viewer_loupe_zoom = (s.prefs.viewer_loupe_zoom + step).clamp(1.5, 8.0);
                return true;
            }
            let invert = ev.mods.ctrl || ev.mods.cmd || ev.mods.alt;
            if active_is_video(s) && s.viewer_compare_item.is_none() && !invert {
                step_active_video_rate(s, if y > 0.0 { 1 } else { -1 });
                return true;
            }
            let do_nav = matches!(
                s.prefs.viewer_wheel_mode,
                crate::state::ViewerWheelMode::Navigate
            ) ^ invert;
            if do_nav {
                if y < 0.0 {
                    s.select_next_item();
                } else {
                    s.select_prev_item();
                }
            } else {
                let next = if y > 0.0 {
                    zoom_in(s.viewer_zoom)
                } else {
                    zoom_out(s.viewer_zoom)
                };
                set_zoom(s, next, stage);
            }
            true
        });
    if edit::is_checker_background(state) {
        body = body.child(edit::stage_checker_layer(
            "viewer-pane-checker",
            (width, (height - caption - TOP_BAR_HEIGHT).max(1.0)),
        ));
    }
    body = body.child(stage_media(
        state,
        &viewer_theme,
        &colors,
        active,
        stage,
        ViewerSurface::Pane,
        false,
    ));
    if let Some(item) = active {
        body = crate::grid::viewer_item_menu(body, item);
    }
    if state.viewer_loupe_active && !is_video {
        body = body.cursor(Cursor::Crosshair);
    }
    if let Some(lens) = loupe_lens_overlay(state, ViewerSurface::Pane, loupe_geom) {
        body = body.child(lens);
    }

    col()
        .key("viewer-pane")
        .w(width)
        .h_full()
        .min_h(0.0)
        .fill(edit::canvas_fill(state))
        .child(header)
        .child(body)
}

/// Renders the full-bleed lightbox viewer.
pub fn viewer_view(state: &DesktopState, theme: &PhoenixTheme, cx: &mut Cx<DesktopState>) -> El {
    viewer_view_inner(state, theme, cx, false)
}

fn viewer_view_inner(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
    detached: bool,
) -> El {
    // The lightbox keeps a dark-room canvas in both app themes, so all chrome resolves against
    // the dark palette to hold >= 4.5:1 text contrast even when `state.dark == false`.
    let viewer_theme = theme.viewer();
    let colors = ViewerColors::dark_room();
    // Ensure native OS window controls (minimize/maximize/close) paint in crisp white over the
    // dark-room viewer titlebar even when Windows is in Light Mode!
    cx.caption_color(viewer_theme.glass_text_primary);
    let inspector_open = state.viewer_inspector_open;
    // The window, not the requested state, says whether the viewer is full screen: leaving
    // full screen from the OS (green button, F11, Win+Up) never runs a viewer handler, so the
    // flag alone would keep offering "Exit fullscreen" for a window that is already windowed.
    let fullscreen = cx.is_full_screen();
    let scale = cx.env().scale;
    let inspector_w = if inspector_open {
        state.inspector_width
    } else {
        0.0
    };
    let active = active_summary(state);
    sync_native_video_player(state, active);
    sync_viewer_scrub(state, active);
    let video_active =
        active.filter(|it| it.kind == MediaKind::Video && comparison_partner(state, it).is_none());
    let video_playing = video_active.is_some_and(active_video_playing);
    let video_overlay_shown = video_active
        .is_none_or(|it| active_video_overlay_visible(state, it, fullscreen, video_playing));
    let chrome = !state.viewer_chrome_hidden && video_overlay_shown;
    let layout = StageLayout::new(state, active, stage_bounds(cx.window_size(), inspector_w));
    let stage = layout.size;
    // The window's own controls sit over the top bar: the macOS traffic lights on the left,
    // the Windows / GNOME caption buttons on the right (unless the docked inspector is the
    // rightmost pane, whose header clears them). Full screen draws none of them.
    let chrome_insets = cx.chrome_insets();
    let bar_insets = if fullscreen {
        (0.0, 0.0)
    } else {
        (
            chrome_insets.leading.max(0.0),
            if inspector_open {
                0.0
            } else {
                chrome_insets.trailing.max(0.0)
            },
        )
    };
    let index = state.selected_item.and_then(|id| state.store.index_of(id));
    if let Some(index) = index {
        // Rows around the active item (stage neighbours and the filmstrip) hydrate on demand.
        state.store.request_around(index, FILMSTRIP_NEIGHBOURS + 2);
    }

    let mut content = row()
        .key("viewer-content")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(stage_row(
            state,
            &viewer_theme,
            &colors,
            active,
            index,
            layout,
            chrome,
            detached,
            fullscreen,
        ));
    if inspector_open {
        // Native equivalent of the Eagle inspector plugin: the metadata pane docks beside the
        // stage instead of floating over it, so the photo never hides under the panel.
        content = content.child(crate::inspector::inspector_view(
            state,
            &viewer_theme,
            cx,
            state.inspector_width,
        ));
    }

    let mut root = col()
        .key("viewer")
        .w_full()
        .h_full()
        .fill(edit::canvas_fill(state));
    if let Some(video_id) = video_active.map(|it| it.id) {
        let stage_w = stage_bounds(cx.window_size(), inspector_w).0;
        root = attach_video_overlay_pointer_handlers(
            root,
            video_id,
            video_playing,
            inspector_open.then_some(stage_w),
        );
    }
    root = root.child(content);

    if chrome {
        root = root.child(filmstrip(state, &viewer_theme, &colors, index).pin(
            Some(0.0),
            None,
            Some(inspector_w),
            Some(0.0),
        ));
        root = root.child(top_bar(
            state,
            &viewer_theme,
            &colors,
            active,
            index,
            stage,
            inspector_open,
            fullscreen,
            detached,
            scale,
            bar_insets,
        ));
    }

    if state.viewer_slideshow_menu_open && chrome {
        root = root.child(slideshow_options_popover(state, &viewer_theme, &colors));
    }
    for overlay in edit::root_overlays(
        state,
        &viewer_theme,
        &colors,
        chrome,
        inspector_w,
        stage,
        active,
        scale,
    ) {
        root = root.child(overlay);
    }

    root
}

/// Keeps the video scrub preview in step with the viewer: asks for the active video's frame
/// strip (a no-op once cached or running) and moves the preview to the transport position.
fn sync_viewer_scrub(state: &DesktopState, active: Option<&ItemSummary>) {
    match active.filter(|item| item.kind == MediaKind::Video) {
        Some(item) => {
            let path = if state.scrub.has_strip(item.id) {
                None
            } else {
                state.viewer_original_path(item.id)
            };
            state
                .scrub
                .viewer_open(item.id, path.as_deref(), item.duration_ms.unwrap_or(0));
            state
                .scrub
                .viewer_set_fraction(item.id, playback_state_for(item).progress());
        }
        None => state.scrub.viewer_close(),
    }
}

/// Advances the playing video's transport by wall-clock time and moves the preview to the
/// matching strip frame (called from the poll hook). Returns `true` while it is playing so the
/// viewer keeps repainting.
pub fn tick_playback(state: &DesktopState, now_s: f64) -> bool {
    thread_local! {
        static LAST_TICK: Cell<Option<f64>> = const { Cell::new(None) };
    }
    // The inspector preview never plays alongside a viewer (and stops when its panel closes);
    // a change in its player (loaded, failed) repaints once.
    let inspector_changed = crate::inspector::tick_inspector_video(state);
    if !state.any_viewer_open() {
        stop_video_player();
        edit::clear_grayscale_cache_if_active();
        clear_font_preview_cache_if_active();
        clear_model3d_preview_cache_if_active();
        ANIM_SESSION.with(|slot| *slot.borrow_mut() = None);
        LAST_TICK.with(|last| last.set(None));
        state.scrub.set_playing(false);
        return inspector_changed;
    }
    let anim_playing =
        active_summary(state).is_some_and(is_animated_image_item) && tick_animated_session(now_s);
    let active_video = active_summary(state).filter(|item| is_playable_media(item));
    sync_ab_item(active_video.map(|it| it.id));
    let Some(item) = active_video else {
        LAST_TICK.with(|last| last.set(None));
        state.scrub.set_playing(false);
        return anim_playing || inspector_changed;
    };
    let ab = ab_loop_for(item.id);
    let last_pos = AB_LOOP.with(|cell| cell.get().and_then(|s| s.last_pos_ms));
    let scrubbing = SCRUB_DRAG.with(Cell::get).is_some();
    // Native hardware-accelerated playback: enforce the A–B repeat and keep repainting while it
    // plays or seeks so the timecode and seek bar stay fluid.
    let native = NATIVE_PLAYER.with(|slot| {
        let guard = slot.borrow();
        let sess = guard.as_ref().filter(|s| {
            s.item_id == item.id && !matches!(s.player.state(), PlayerState::Failed(_))
        })?;
        let mut pos_ms = (sess.player.time().max(0.0) * 1000.0).round() as u64;
        let can_enforce_ab = !scrubbing
            && !sess.player.is_seeking()
            && (sess.player.is_playing() || matches!(sess.player.state(), PlayerState::Ended));
        if can_enforce_ab && let Some(a_ms) = ab.enforce(pos_ms, last_pos) {
            sess.player.seek(a_ms as f64 / 1000.0);
            if matches!(sess.player.state(), PlayerState::Ended) {
                sess.player.play();
            }
            pos_ms = a_ms;
        }
        Some((pos_ms, sess.player.is_playing() || sess.player.is_seeking()))
    });
    if let Some((pos_ms, active)) = native {
        note_ab_position(item.id, pos_ms);
        state.scrub.set_playing(active);
        return active || inspector_changed;
    }
    if !playback_state_for(item).playing {
        LAST_TICK.with(|last| last.set(None));
        state.scrub.set_playing(false);
        return inspector_changed;
    }
    state.scrub.set_playing(true);
    let last = LAST_TICK.with(|last| last.replace(Some(now_s)));
    let delta_ms = last.map_or(0.0, |last| ((now_s - last).max(0.0) * 1_000.0).min(250.0)) as u64;
    let duration = item.duration_ms.unwrap_or(0);
    let rate = clamp_rate(state.prefs.video_rate);
    let mut pos_ms = 0;
    with_playback(item.id, duration, |playback| {
        playback.set_rate(rate);
        pos_ms = playback.advance(delta_ms);
        if let Some(a_ms) = ab.enforce(pos_ms, last_pos) {
            pos_ms = playback.scrub_to(a_ms);
            playback.playing = true;
        }
    });
    note_ab_position(item.id, pos_ms);
    state
        .scrub
        .viewer_set_fraction(item.id, playback_state_for(item).progress());
    true
}

/// Records the clip position seen this tick (for A–B loop-wrap detection).
fn note_ab_position(item: ItemId, pos_ms: u64) {
    AB_LOOP.with(|cell| {
        if let Some(mut s) = cell.get().filter(|s| s.item == item) {
            s.last_pos_ms = Some(pos_ms);
            cell.set(Some(s));
        }
    });
}

/// The active item's summary, if its chunk is resident in the item store.
fn active_summary(state: &DesktopState) -> Option<&ItemSummary> {
    let id = state.selected_item?;
    state.store.get_by_id(id)
}

/// Central stage: previous, the media, next. The media cell clips so a zoomed or panned image
/// stays inside the stage instead of painting over the filmstrip. In distraction-free mode the
/// steppers step aside so the media owns every edge of the window.
#[allow(clippy::too_many_arguments)]
fn stage_row(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    active: Option<&ItemSummary>,
    index: Option<usize>,
    layout: StageLayout,
    chrome: bool,
    detached: bool,
    fullscreen: bool,
) -> El {
    let total = state.store.len();
    let at_start = index.is_none_or(|index| index == 0);
    let at_end = index.is_none_or(|index| index + 1 >= total);

    let mut bar = row()
        .key("viewer-stage")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .items_center();

    let crop = state.active_crop().is_some();
    let StageLayout {
        size: stage,
        side,
        top,
        bottom,
    } = layout;
    bar = bar.px(side).pt(top).pb(bottom);
    if edit::is_checker_background(state) {
        bar = bar.child(edit::stage_checker_layer(
            "viewer-stage-checker",
            (stage.0 + 2.0 * side, stage.1 + top + bottom),
        ));
    }

    let loupe_on = side == 0.0 && state.viewer_loupe_active && image_tools_apply(active);
    let surface = if detached {
        ViewerSurface::Detached
    } else {
        ViewerSurface::Lightbox
    };
    let loupe_geom = if loupe_on {
        active.and_then(|item| LoupeGeom::new(state, item, stage, (0.0, 0.0)))
    } else {
        None
    };
    let mut media_stage = el()
        .key("viewer-media-stage")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .center()
        .clip_soft(0.0)
        .on_background_press(|state: &mut DesktopState| {
            state.viewer_tap = Default::default();
            toggle_viewer_overlay(state);
        })
        .on_wheel(
            move |state: &mut DesktopState, ev: WheelEvent, _tx: &mut Tx| {
                if ev.dy.abs() < 0.01 {
                    return false;
                }
                if state.viewer_loupe_active {
                    let step = if ev.dy > 0.0 { 0.5 } else { -0.5 };
                    state.prefs.viewer_loupe_zoom =
                        (state.prefs.viewer_loupe_zoom + step).clamp(1.5, 8.0);
                    return true;
                }
                let invert = ev.mods.ctrl || ev.mods.cmd || ev.mods.alt;
                if active_is_video(state) && state.viewer_compare_item.is_none() && !invert {
                    step_active_video_rate(state, if ev.dy > 0.0 { 1 } else { -1 });
                    return true;
                }
                let zoom_mode = match state.prefs.viewer_wheel_mode {
                    ViewerWheelMode::Zoom => !invert,
                    ViewerWheelMode::Navigate => invert,
                };
                if zoom_mode {
                    let next = if ev.dy > 0.0 {
                        zoom_in(state.viewer_zoom)
                    } else {
                        zoom_out(state.viewer_zoom)
                    };
                    set_zoom(state, next, stage);
                } else if ev.dy < 0.0 {
                    state.select_next_item();
                } else {
                    state.select_prev_item();
                }
                true
            },
        )
        .on_hover_change(
            move |_state: &mut DesktopState, hovered: bool, tx: &mut Tx| {
                loupe_hover_change(surface, loupe_geom, hovered, tx);
            },
        )
        .on_pointer_move_local(
            move |_state: &mut DesktopState, ev: PointerEvent, tx: &mut Tx| {
                loupe_pointer_move(surface, loupe_geom, (0.0, 0.0), &ev, tx);
            },
        )
        .on_layout_tx(
            move |_state: &mut DesktopState, rect: [f32; 4], tx: &mut Tx| {
                loupe_stage_layout(surface, loupe_geom, rect, tx);
            },
        )
        .child(stage_media(
            state, theme, colors, active, stage, surface, fullscreen,
        ));

    if let Some(item) = active {
        media_stage = crate::grid::viewer_item_menu(media_stage, item);
    }
    if loupe_on {
        media_stage = media_stage.cursor(Cursor::Crosshair);
    }
    if let Some(lens) = loupe_lens_overlay(state, surface, loupe_geom) {
        media_stage = media_stage.child(lens);
    }

    bar = bar.child(media_stage);

    if chrome && !crop {
        let y = ((stage.1 + top + bottom - STEP_SIZE) * 0.5).max(0.0);
        bar = bar.child(
            step_button(
                "viewer-prev",
                "Previous item",
                &assets::CARET_LEFT,
                theme,
                at_start,
                DesktopState::select_prev_item,
            )
            .pin(Some(STAGE_INSET), Some(y), None, None),
        );
        bar = bar.child(
            step_button(
                "viewer-next",
                "Next item",
                &assets::CARET_RIGHT,
                theme,
                at_end,
                DesktopState::select_next_item,
            )
            .pin(None, Some(y), Some(STAGE_INSET), None),
        );
    }
    bar
}

/// The active comparison partner when side-by-side compare is active and resolves to a distinct,
/// still-present item. Shared by `viewer_view_inner` and `stage_media` so pointer tracking and
/// video-stage rendering never diverge.
fn comparison_partner<'a>(state: &'a DesktopState, item: &ItemSummary) -> Option<&'a ItemSummary> {
    state
        .viewer_compare_item
        .filter(|id| *id != item.id)
        .and_then(|id| state.store.get_by_id(id))
}

/// What fills the media stage: the active photo, the side-by-side comparator, or the empty hint.
fn stage_media(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    active: Option<&ItemSummary>,
    stage: (f32, f32),
    surface: ViewerSurface,
    fullscreen: bool,
) -> El {
    let Some(item) = active else {
        return media_box("viewer-media", state, colors, None, stage);
    };
    let comparison = comparison_partner(state, item);
    match comparison {
        Some(other) => compare_stage(state, colors, item, other, stage),
        // Videos play directly on the full GPU stage via `rune::Player` + `El::video` with
        // in-stage overlay controls (works in Fullscreen, Lightbox, Docked & Detached windows!).
        None if item.kind == MediaKind::Video => {
            video_stage(state, theme, colors, item, stage, surface, fullscreen)
        }
        None if is_animated_image_item(item) => animated_stage(state, theme, colors, item, stage),
        None if is_file_card_kind(item.kind) => file_card(state, theme, colors, item, stage),
        None => media_box("viewer-media", state, colors, Some(item), stage)
            .children(crate::comments_ui::viewer_regions(state, item, theme)),
    }
}

/// Non-interactive poster frame used behind `video_stage` so it never hijacks play/pause clicks.
/// Uses a clean matte black backdrop (never a bright palette gradient or monogram) so switching
/// between videos never flashes color bars before the first decoded frame appears.
fn video_poster(state: &DesktopState, _colors: &ViewerColors, item: &ItemSummary) -> El {
    let photo = stage_pixels(state, item);
    let mut media = el()
        .key("viewer-media")
        .instant_changes()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(rgba(0, 0, 0, 1.0))
        .center();
    if let Some(pixels) = photo {
        media = media.pixels_fit(&pixels, SurfaceFit::Fit);
    }
    media
}

/// Full-stage native GPU video player (`rune::Player` + `El::video`) with hover-revealed in-stage
/// overlay controls (scrub bar, play/pause, ±10s, frame step, volume slider, speed, loop, external).
fn video_stage(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    item: &ItemSummary,
    stage: (f32, f32),
    surface: ViewerSurface,
    fullscreen: bool,
) -> El {
    let compact_overlay = surface == ViewerSurface::Pane;
    let id = item.id;
    let native_info = NATIVE_PLAYER.with(|slot| {
        let mut guard = slot.borrow_mut();
        guard.as_mut().filter(|s| s.item_id == id).map(|s| {
            let pstate = s.player.state();
            let ns = s.player.natural_size();
            if !matches!(pstate, PlayerState::Loading | PlayerState::Failed(_)) && ns.is_some() {
                s.ever_ready = true;
            }
            (
                s.player.clone(),
                pstate,
                ns,
                s.player.is_playing(),
                s.ever_ready,
            )
        })
    });
    let fallback_pb = playback_state_for(item);
    let playing = match &native_info {
        Some((_, PlayerState::Failed(_), _, _, _)) | None => fallback_pb.playing,
        Some((_, _, _, is_playing, _)) => *is_playing,
    };

    // Prefer real decoded video dimensions (`natural_size`) so portrait/square videos never squash
    // into 16:9 when SQLite dimensions were 0×0.
    let (vid_w, vid_h) = native_info
        .as_ref()
        .and_then(|(_, _, ns, _, _)| *ns)
        .filter(|(w, h)| *w > 0 && *h > 0)
        .or_else(|| {
            state
                .selected_item_detail
                .as_ref()
                .filter(|d| d.id == id && d.width > 0 && d.height > 0)
                .map(|d| (d.width, d.height))
        })
        .or_else(|| (item.width > 0 && item.height > 0).then_some((item.width, item.height)))
        .unwrap_or((16, 9));
    let ratio = vid_w as f32 / vid_h as f32;
    let max_w = stage.0.max(240.0);
    let max_h = stage.1.max(180.0);
    let fitted = player_ui::box_size((max_w, max_h), ratio);
    let surface_fit = player_ui::surface_fit();

    let poster_box = video_poster(state, colors, item);
    let mut box_el = el()
        .key("viewer-video-stage")
        .instant_changes()
        .size(fitted.0, fitted.1)
        .radius(ui::RADIUS_SMALL)
        .clip_rounded(ui::RADIUS_SMALL)
        .fill(rgba(0, 0, 0, 1.0))
        .shadow(10.0, 32.0, colors.shadow);
    if compact_overlay {
        // In the docked preview pane there is no outer lightbox root, so attach pointer
        // tracking directly to the video stage. In lightbox/detached viewer windows the outer
        // `viewer` root tracks the entire stage (including letterbox, top bar, and filmstrip).
        box_el = attach_video_overlay_pointer_handlers(box_el, id, playing, None);
    }
    // Click-to-play/pause lives on a sibling hit layer *behind* the transport dock rather than on
    // the stage itself, so presses on the timeline, volume or dock buttons can never bubble up
    // into a stray play/pause toggle.
    let hit_layer = el()
        .key("viewer-video-hit")
        .focusable(true)
        .role("button")
        .label(if playing { "Pause video" } else { "Play video" })
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
            // A single click toggles playback after a short wait, so a double click can go
            // fullscreen without pausing and resuming the clip on the way.
            player_ui::picture_pressed(state, tx);
        })
        .on_double_press(move |state: &mut DesktopState, tx: &mut Tx| {
            player_ui::picture_double_pressed();
            surface.toggle_video_fullscreen(state, tx, fullscreen);
        });

    let mut failed_err: Option<String> = None;
    match native_info {
        Some((_player, PlayerState::Failed(err), _, _, _)) => {
            failed_err = Some(err);
            box_el = box_el.child(poster_box);
            if state.scrub.viewer_frame(id).is_some() {
                box_el = box_el.child(
                    el().key("viewer-scrub-frame")
                        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .pixels_fit(&state.scrub.viewer_display, SurfaceFit::Fit),
                );
            }
        }
        Some((player, pstate, natural_size, _, ever_ready)) => {
            // Only show the poster before the first decoded frame renders; never flash Frame 0
            // back onto the stage if a seek transiently reports Loading.
            if !ever_ready && (matches!(pstate, PlayerState::Loading) || natural_size.is_none()) {
                box_el = box_el.child(poster_box);
            }
            box_el = box_el.child(
                el().key("viewer-video")
                    .instant_changes()
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .video(&player, surface_fit),
            );
        }
        None => {
            box_el = box_el.child(poster_box);
            if state.scrub.viewer_frame(id).is_some() {
                box_el = box_el.child(
                    el().key("viewer-scrub-frame")
                        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .pixels_fit(&state.scrub.viewer_display, SurfaceFit::Fit),
                );
            }
        }
    }

    // Auto-hiding / hover-revealed in-stage overlay controls directly over the bottom of the
    // video: hides immediately on unpause, reveals on pointer movement, and fades out after
    // `VIDEO_IDLE_FADE_S` of stillness (while staying open during active seek drags or open menus).
    let dock_visible = active_video_overlay_visible(state, item, fullscreen, playing);
    let chrome_shown = !compact_overlay && !state.viewer_chrome_hidden && dock_visible;

    // Keep the decoded frame fixed. Only lift the controls by the part of each bar
    // that overlaps the fitted picture (letterboxing can already provide clearance).
    let gap = ((stage.1 - fitted.1) * 0.5).max(0.0);
    let overlap = |bar: f32| {
        if !chrome_shown {
            0.0
        } else {
            (bar - gap).max(0.0)
        }
    };
    let top = overlap(TOP_BAR_HEIGHT);
    let bottom = overlap(FILMSTRIP_HEIGHT);
    let fitted = (fitted.0, (fitted.1 - top - bottom).max(0.0));
    let mut overlay = el()
        .key("viewer-video-controls")
        .pin(Some(0.0), Some(top), Some(0.0), Some(bottom))
        .instant_changes();
    box_el = box_el.child(hit_layer);

    // The dock already has Play. A second indicator is useful only if it fits
    // above the transport and its gradient, including on a stacked video pane.
    let rows = if fitted.1 >= 300.0 { 2.0 } else { 1.0 };
    let dock = DOCK_INSET
        + 16.0
        + TIMELINE_H
        + ui::GAP_INLINE
        + rows * (DOCK_CTL_H + 2.0)
        + (rows - 1.0) * 4.0;
    let diameter = if compact_overlay { 36.0 } else { 56.0 };
    let available = fitted.1 - dock - 8.0;
    if !playing && failed_err.is_none() && available >= diameter + 8.0 && dock_visible {
        let top = ((fitted.1 - diameter) * 0.5).min((available - diameter) * 0.75);
        overlay = overlay.child(
            el().key("viewer-video-center-play")
                .absolute((fitted.0 - diameter) * 0.5, top)
                .size(diameter, diameter)
                .radius(diameter * 0.5)
                .center()
                .fill(rgba(12, 13, 18, 0.64))
                .backdrop_blur(16.0)
                .border(1.0, rgba(255, 255, 255, 0.22))
                .child(icon(&assets::PLAY_FILLED, diameter * 0.43).color(theme.glass_text_primary)),
        );
    }

    // A codec Media Foundation / AVFoundation cannot decode gets a prominent hand-off card; the
    // dock's own "Open in Default Player" button stays available for every clip regardless.
    if let Some(err) = failed_err {
        overlay = overlay.child(
            row()
                .key("viewer-video-fallback-pill")
                .pin(None, Some(12.0), Some(12.0), None)
                .h(30.0)
                .px(10.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .radius(ui::RADIUS_CONTROL)
                .continuous_corners()
                .fill(rgba(20, 20, 24, 0.86))
                .backdrop_blur(18.0)
                .border(1.0, colors.hair)
                .role("button")
                .label("Open in Default Player")
                .help(err)
                .child(
                    text("Can't play here · Open in Default Player")
                        .font(TYPE_MICRO_CONTROL)
                        .color(rgba(240, 240, 244, 0.96)),
                )
                .child(icon(&assets::EXTERNAL_LINK, 13.0).color(rgba(240, 240, 244, 0.85)))
                .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
                    open_item_external(state, tx, id);
                }),
        );
    }

    if dock_visible {
        overlay = overlay.child(video_overlay_controls(
            item, state, theme, colors, fitted, surface, fullscreen,
        ));
    }
    // Player extras: subtitles under the controls, then the seek bar bubble, menus and the
    // help / stats panels above them.
    if let Some(subtitle) = player_ui::subtitle_overlay(state, item, fitted, dock_visible) {
        overlay = overlay.child(subtitle);
    }
    if dock_visible {
        if let Some(bubble) = player_ui::hover_preview(state, theme, item, fitted) {
            overlay = overlay.child(bubble);
        }
        if let Some(menu) = player_ui::menu_overlay(state, theme, item, fitted) {
            overlay = overlay.child(menu);
        }
    }
    if dock_visible && crate::funscript::enabled(state) {
        let pos = transport_for(state, item).pos_ms as i64;
        if let Some(graph) = crate::funscript::ui::graph_overlay(pos, theme, fitted) {
            overlay = overlay.child(graph);
        }
        if let Some(panel) = crate::funscript::ui::panel(state, theme, item, fitted) {
            overlay = overlay.child(panel);
        }
    }
    if let Some(stats) = player_ui::stats_overlay(state, theme, item) {
        overlay = overlay.child(stats);
    }
    if let Some(help) = player_ui::help_overlay(theme) {
        overlay = overlay.child(help);
    }

    box_el.child(overlay)
}

/// Seconds of pointer stillness before hidden-chrome video controls fade out.
pub const VIDEO_IDLE_FADE_S: f64 = 2.5;

/// Whether the active video is currently playing (checking native GPU player first, then fallback).
fn active_video_playing(item: &ItemSummary) -> bool {
    let id = item.id;
    let native = NATIVE_PLAYER.with(|slot| {
        let guard = slot.borrow();
        guard
            .as_ref()
            .filter(|s| s.item_id == id && !matches!(s.player.state(), PlayerState::Failed(_)))
            .map(|s| s.player.is_playing())
    });
    native.unwrap_or_else(|| playback_state_for(item).playing)
}

/// Unified visibility of the video player overlay: controls both the in-stage transport dock and
/// (when `!state.viewer_chrome_hidden`) all surrounding viewer chrome (top bar, filmstrip,
/// prev/next steppers, and floating edit overlays) so nothing stays half-hidden during playback.
fn active_video_overlay_visible(
    state: &DesktopState,
    item: &ItemSummary,
    fullscreen: bool,
    playing: bool,
) -> bool {
    let id = item.id;
    let keep_overlay_open = SCRUB_DRAG.with(|c| c.get().is_some_and(|(pid, _)| pid == id))
        || player_ui::with_ui(|u| u.menu.is_some())
        || crate::funscript::with_session(|s| s.panel_open)
        || state.viewer_slideshow_menu_open
        || state.viewer_edit.menu.is_some()
        || state.active_crop().is_some();
    if keep_overlay_open {
        return true;
    }
    let autoplay_hidden = playing && AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.get() == Some(id));
    let effective_last_move = if autoplay_hidden {
        state.viewer_clock_s - VIDEO_IDLE_FADE_S - 1.0
    } else {
        state.last_viewer_pointer_move_s
    };
    video_overlay_visible(
        state.viewer_chrome_hidden,
        state.viewer_video_hovering,
        fullscreen,
        playing,
        state.viewer_clock_s,
        effective_last_move,
    )
}

/// Attaches hover and pointer-movement tracking for video overlay auto-hide/reveal.
/// `stage_max_x` excludes the docked right inspector pane so moving the pointer inside the
/// inspector does not pop the video overlay back over the stage.
fn attach_video_overlay_pointer_handlers(
    el: El,
    id: ItemId,
    playing: bool,
    stage_max_x: Option<f32>,
) -> El {
    el.on_hover_change(move |s: &mut DesktopState, over: bool, tx: &mut Tx| {
        if !over {
            s.viewer_video_hovering = false;
            LAST_VIDEO_POINTER_POS.with(|c| c.set(None));
        } else if stage_max_x.is_none() {
            let was_over = s.viewer_video_hovering;
            s.viewer_video_hovering = true;
            if !was_over && AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.get() != Some(id)) {
                s.last_viewer_pointer_move_s = s.viewer_clock_s;
                if s.viewer_chrome_hidden || playing {
                    tx.wake_after(std::time::Duration::from_secs_f64(VIDEO_IDLE_FADE_S + 0.05));
                }
            }
        }
    })
    .on_pointer_move_local(move |s: &mut DesktopState, p: PointerEvent, tx: &mut Tx| {
        if stage_max_x.is_some_and(|max_x| p.x >= max_x) {
            s.viewer_video_hovering = false;
            LAST_VIDEO_POINTER_POS.with(|c| c.set(None));
            return;
        }
        s.viewer_video_hovering = true;
        let pos = (p.window_x, p.window_y);
        let autoplay_suppressed = AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.get() == Some(id));
        let moved = LAST_VIDEO_POINTER_POS.with(|cell| {
            let changed = match cell.get() {
                Some((lx, ly)) => (lx - pos.0).abs() > 0.5 || (ly - pos.1).abs() > 0.5,
                // When an autoplaying video just mounted under the cursor, treat the initial
                // hit position as an anchor and wait for real pointer displacement.
                None => !autoplay_suppressed,
            };
            cell.set(Some(pos));
            changed
        });
        if moved {
            AUTOPLAY_OVERLAY_HIDDEN.with(|c| c.set(None));
            s.last_viewer_pointer_move_s = s.viewer_clock_s;
            if s.viewer_chrome_hidden || playing {
                tx.wake_after(std::time::Duration::from_secs_f64(VIDEO_IDLE_FADE_S + 0.05));
            }
        }
    })
}

/// Toggles the viewer chrome and video overlay immediately (Tab, top-bar Hide button, More menu).
pub fn toggle_viewer_overlay(state: &mut DesktopState) {
    let hide = !state.viewer_chrome_hidden;
    state.viewer_chrome_hidden = hide;
    state.viewer_tap = Default::default();
    if hide {
        state.viewer_slideshow_menu_open = false;
        state.viewer_edit.menu = None;
        player_ui::with_ui(|u| u.menu = None);
        crate::funscript::with_session(|s| s.panel_open = false);
        state.last_viewer_pointer_move_s = state.viewer_clock_s - VIDEO_IDLE_FADE_S - 1.0;
    } else {
        state.last_viewer_pointer_move_s = state.viewer_clock_s;
    }
}

/// Whether the in-stage video controls show.
/// - While paused with chrome visible (`!chrome_hidden && !playing`), controls stay shown.
/// - While playing (`playing`) or when chrome is explicitly hidden (`chrome_hidden`), controls
///   auto-hide immediately on unpause / hide and after [`VIDEO_IDLE_FADE_S`] of pointer stillness,
///   revealing smoothly on pointer movement while hovering.
pub fn video_overlay_visible(
    chrome_hidden: bool,
    hovering: bool,
    _fullscreen: bool,
    playing: bool,
    now_s: f64,
    last_move_s: f64,
) -> bool {
    if !chrome_hidden && !playing {
        return true;
    }
    hovering && now_s - last_move_s < VIDEO_IDLE_FADE_S
}

/// Height of the transport dock and its gap from the stage's bottom edge, for popups above it.
pub(crate) use player_ui::dock_clearance;
/// [`DOCK_INSET`] for the funscript plugin's overlays.
pub(crate) const DOCK_INSET_PUB: f32 = DOCK_INSET;

/// The active video when the viewer is showing one: `(item, duration_ms)` (funscript plugin).
pub(crate) fn funscript_probe(state: &DesktopState) -> Option<(ItemId, u64)> {
    if !state.any_viewer_open() {
        return None;
    }
    let item = active_summary(state).filter(|it| it.kind == MediaKind::Video)?;
    Some((item.id, item.duration_ms.unwrap_or(0)))
}

/// The active video's position for device sync: `(item, position_ms, rate, playing)`.
pub(crate) fn funscript_sample(state: &DesktopState) -> Option<(ItemId, u64, f32, bool)> {
    let (id, _) = funscript_probe(state)?;
    let item = active_summary(state)?;
    let t = transport_for(state, item);
    Some((id, t.pos_ms, t.rate, t.playing && !t.seeking))
}

/// Puts the player extras into a named state for `--snap` scenes (see `player_ui::scene`).
pub fn player_scene(state: &DesktopState, which: &str) {
    player_ui::scene(state, which);
}

/// Poll-hook entry for the player extras (click debounce, subtitles, resume, background results);
/// `true` when something changed.
pub fn poll_player_extras(state: &mut DesktopState, now_s: f64) -> bool {
    player_ui::poll(state, now_s)
}

/// Records the poll clock for pointer-move stamps; returns `true` on the poll where the
/// fullscreen idle fade becomes due so the frame that hides the controls is drawn.
pub fn note_viewer_clock(state: &mut DesktopState, now_s: f64) -> bool {
    let prev = state.viewer_clock_s;
    state.viewer_clock_s = now_s;
    let due = state.last_viewer_pointer_move_s + VIDEO_IDLE_FADE_S;
    prev < due && now_s >= due
}

/// Kinds the stage shows as a file card instead of a zoomable photo or video player.
fn is_file_card_kind(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Other)
}

/// Whether a file is audio, judged by extension (the library files audio under `Other`).
fn is_audio_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus" | "wma"
    )
}

/// Label of the primary file-card button: bookmarks open in the browser, media that plays opens
/// in the default player, every other document in the default app.
fn open_button_label(item: &ItemSummary) -> &'static str {
    if is_url_ext(&item.ext) {
        "Open in Browser"
    } else if item.kind == MediaKind::Video || is_audio_ext(&item.ext) {
        "Open in Default Player"
    } else {
        "Open in Default App"
    }
}

/// Deterministic 40-bar waveform heights in `[0.18, 1.0]` seeded by an audio item's id/size.
fn audio_waveform_bars(item: &ItemSummary) -> [f32; 40] {
    let mut bars = [0.25_f32; 40];
    let mut x = (item.id.0 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ item.size_bytes;
    for (i, slot) in bars.iter_mut().enumerate() {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let raw = ((x >> 33) as f32) / (u32::MAX as f32);
        // Taper slightly at the ends for a natural acoustic envelope.
        let edge = 1.0 - ((i as f32 - 19.5).abs() / 24.0).powi(2) * 0.45;
        *slot = (0.18 + raw * 0.82 * edge).clamp(0.18, 1.0);
    }
    bars
}

/// Full-stage animated image viewer (GIF, APNG, animated WebP) with frame playback, play/pause,
/// single-frame stepping, and an interactive frame scrubber.
fn animated_stage(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    item: &ItemSummary,
    stage: (f32, f32),
) -> El {
    if let Some(cropping) = edit::crop_media(state, colors, item) {
        return cropping;
    }
    let anim_snapshot = ANIM_SESSION.with(|slot| {
        let guard = slot.borrow();
        guard
            .as_ref()
            .filter(|s| s.item_id == item.id)
            .map(|s| match &s.load {
                AnimLoadState::Loading => (None, None, 0, 0, s.playing, false, None, true),
                AnimLoadState::Failed(msg) => {
                    (None, None, 0, 0, false, false, Some(msg.clone()), false)
                }
                AnimLoadState::Ready { frames, truncated } => {
                    let px = frames.get(s.frame_idx).map(|(p, _)| p.clone());
                    let next_px = (frames.len() > 1)
                        .then(|| {
                            let next_idx = (s.frame_idx + 1) % frames.len();
                            frames.get(next_idx).map(|(p, _)| p.clone())
                        })
                        .flatten();
                    (
                        px,
                        next_px,
                        s.frame_idx,
                        frames.len(),
                        s.playing,
                        *truncated,
                        None,
                        false,
                    )
                }
            })
    });

    let mut wrapper = el().key("viewer-anim-stage").w(stage.0).h(stage.1).center();
    if let Some((Some(ref pixels), ref next_pixels, _, _, _, _, _, _)) = anim_snapshot {
        if let Some(next_px) = next_pixels {
            edit::prefetch_grayscale_frame(state, next_px);
        }
        let ratio = stage_ratio(state, item);
        let zoom = clamp_zoom(state.viewer_zoom);
        let pan = clamp_pan(state.viewer_pan, zoom, stage);
        let fitted_w = fit_extent(ratio, stage);
        let fitted = (fitted_w, if ratio > 0.0 { fitted_w / ratio } else { 0.0 });
        let mut frame_el = el()
            .key("viewer-media")
            .aspect_fit(ratio)
            .radius(STAGE_RADIUS)
            .continuous_corners()
            .clip_rounded(STAGE_RADIUS)
            .fill(colors.cell)
            .border(1.0, edit::media_border(state))
            .shadow(24.0, 64.0, rgba(0, 0, 0, 0.62))
            .shadow(4.0, 14.0, rgba(0, 0, 0, 0.42))
            .center()
            .scale(zoom)
            .offset(pan.0, pan.1)
            .instant_changes()
            .on_press(|state: &mut DesktopState, tx: &mut Tx| {
                if state.viewer_tap.press(crate::tap_debounce::mono_s()) {
                    tx.wake_after(crate::tap_debounce::TAP_WINDOW);
                }
            })
            .on_drag(move |state: &mut DesktopState, drag: &mut Drag, tx| {
                if drag.phase == Phase::Down
                    && let Some(restore) = state.viewer_tap.down(drag.clicks)
                {
                    if restore {
                        state.viewer_chrome_hidden = !state.viewer_chrome_hidden;
                    }
                    let (next_zoom, next_pan) = double_click_zoom(
                        state.viewer_zoom,
                        state.viewer_pan,
                        (drag.x, drag.y),
                        (drag.w, drag.h),
                        stage,
                    );
                    state.viewer_zoom = next_zoom;
                    state.viewer_pan = next_pan;
                    tx.instant();
                }
                pan_drag(state, drag, stage);
            });
        frame_el = edit::with_background(frame_el, state, colors, Some(pixels), fitted);
        if state.viewer_edit.eyedropper {
            frame_el = edit::with_eyedropper(frame_el, item.id, Some(pixels.clone()));
        }
        frame_el = frame_el.children(crate::comments_ui::viewer_regions(state, item, theme));
        wrapper = wrapper.child(frame_el);
    } else {
        wrapper = wrapper.child(
            media_box("viewer-media", state, colors, Some(item), stage)
                .children(crate::comments_ui::viewer_regions(state, item, theme)),
        );
    }

    if let Some((_, _, _, _, _, _, ref err_msg, is_loading)) = anim_snapshot
        && !state.viewer_chrome_hidden
    {
        if is_loading {
            wrapper = wrapper.child(
                el().key("viewer-anim-loading-wrap")
                    .pin(Some(0.0), Some(12.0), Some(0.0), None)
                    .center()
                    .child(
                        row()
                            .key("viewer-anim-loading")
                            .h(26.0)
                            .px(10.0)
                            .center_y()
                            .radius(13.0)
                            .fill(rgba(14, 14, 18, 0.82))
                            .border(1.0, colors.hair)
                            .child(
                                text("Loading animation…")
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(colors.text_secondary),
                            ),
                    ),
            );
        } else if err_msg.is_some() {
            wrapper = wrapper.child(
                el().key("viewer-anim-error-wrap")
                    .pin(Some(0.0), Some(12.0), Some(0.0), None)
                    .center()
                    .child(
                        row()
                            .key("viewer-anim-error")
                            .h(26.0)
                            .px(10.0)
                            .center_y()
                            .radius(13.0)
                            .fill(rgba(14, 14, 18, 0.88))
                            .border(1.0, theme.destructive)
                            .child(
                                text("Animation preview unavailable")
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(theme.destructive),
                            ),
                    ),
            );
        }
    }

    if let Some((Some(_), _, frame_idx, total, playing, truncated, _, _)) = anim_snapshot
        && total > 1
        && !state.viewer_chrome_hidden
    {
        let bar_w = (stage.0 - 220.0).clamp(120.0, 320.0);
        let frac = frame_idx as f32 / (total - 1) as f32;
        let count_label = if truncated {
            format!("{} / {total}+", frame_idx + 1)
        } else {
            format!("{} / {total}", frame_idx + 1)
        };
        let capsule = row()
            .key("viewer-anim-controls")
            .h(36.0)
            .px(12.0)
            .gap(8.0)
            .center_y()
            .radius(18.0)
            .continuous_corners()
            .fill(rgba(14, 14, 18, 0.82))
            .border(1.0, colors.hair)
            .child(
                el().key("viewer-anim-toggle")
                    .size(28.0, 28.0)
                    .radius(14.0)
                    .center()
                    .hover_fill(rgba(255, 255, 255, 0.14))
                    .role("button")
                    .label(if playing {
                        "Pause animation"
                    } else {
                        "Play animation"
                    })
                    .on_press(|s: &mut DesktopState| {
                        toggle_animated_play(s.viewer_clock_s);
                    })
                    .child(
                        text(if playing { "❚❚" } else { "▶" })
                            .font(TYPE_MICRO_CONTROL)
                            .color(colors.on_scrim),
                    ),
            )
            .child(
                el().key("viewer-anim-prev")
                    .h(26.0)
                    .px(6.0)
                    .radius(6.0)
                    .center()
                    .hover_fill(rgba(255, 255, 255, 0.14))
                    .role("button")
                    .label("Previous frame")
                    .on_press(|_s: &mut DesktopState| step_animated_frame(-1))
                    .child(text("‹").font(TYPE_BODY_MEDIUM).color(colors.on_scrim)),
            )
            .child(
                el().key("viewer-anim-scrubber")
                    .w(bar_w)
                    .h(20.0)
                    .center_y()
                    .on_drag(move |_s: &mut DesktopState, drag: &mut Drag, _tx| {
                        if drag.cancelled() || !(drag.w.is_finite() && drag.w > 0.0) {
                            return;
                        }
                        let ratio = (drag.x / drag.w).clamp(0.0, 1.0);
                        let idx = (ratio * (total - 1) as f32).round() as usize;
                        seek_animated_frame(idx);
                    })
                    .child(
                        el().w(bar_w)
                            .h(4.0)
                            .radius(2.0)
                            .fill(rgba(255, 255, 255, 0.22))
                            .child(
                                el().w((bar_w * frac).max(4.0))
                                    .h(4.0)
                                    .radius(2.0)
                                    .fill(theme.accent),
                            ),
                    ),
            )
            .child(
                el().key("viewer-anim-next")
                    .h(26.0)
                    .px(6.0)
                    .radius(6.0)
                    .center()
                    .hover_fill(rgba(255, 255, 255, 0.14))
                    .role("button")
                    .label("Next frame")
                    .on_press(|_s: &mut DesktopState| step_animated_frame(1))
                    .child(text("›").font(TYPE_BODY_MEDIUM).color(colors.on_scrim)),
            )
            .child(
                text(count_label)
                    .key("viewer-anim-frame-count")
                    .font(TYPE_MICRO_TABULAR)
                    .color(colors.text_secondary),
            );
        wrapper = wrapper.child(
            el().key("viewer-anim-bar-wrap")
                .pin(Some(0.0), None, Some(0.0), Some(14.0))
                .center()
                .child(capsule),
        );
    }
    wrapper
}

/// Inline audio player stage with acoustic waveform bars, play/pause, ±10s skip, and scrub bar.
fn audio_stage(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    item: &ItemSummary,
    stage: (f32, f32),
) -> El {
    let id = item.id;
    let t = transport_for(state, item);
    let dur_ms = t.dur_ms.max(item.duration_ms.unwrap_or(0));
    let frac = if dur_ms > 0 {
        (t.pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bars = audio_waveform_bars(item);
    let card_w = (stage.0 - 48.0).clamp(260.0, 560.0);
    let wave_w = (card_w - 32.0).max(200.0);
    let bar_count = bars.len();
    let lit_bars = (frac * bar_count as f32).round() as usize;
    let mut waveform = row()
        .key("viewer-audio-waveform")
        .w(wave_w)
        .h(72.0)
        .gap(3.0)
        .center_y()
        .on_drag(move |s: &mut DesktopState, drag: &mut Drag, _tx| {
            if drag.cancelled() || !(drag.w.is_finite() && drag.w > 0.0) || dur_ms == 0 {
                return;
            }
            let ratio = (drag.x / drag.w).clamp(0.0, 1.0);
            let target = (f64::from(ratio) * dur_ms as f64).round() as u64;
            seek_item_to(s, id, dur_ms, target, matches!(drag.phase, Phase::Up));
        });
    for (i, amp) in bars.iter().enumerate() {
        waveform = waveform.child(
            el().key(format!("viewer-audio-bar-{i}"))
                .grow(1.0)
                .h((amp * 64.0).max(8.0))
                .radius(2.0)
                .fill(if i < lit_bars {
                    theme.accent
                } else {
                    rgba(255, 255, 255, 0.24)
                }),
        );
    }
    let controls = row()
        .key("viewer-audio-controls")
        .gap(10.0)
        .center_y()
        .child(
            el().key("viewer-audio-back")
                .h(30.0)
                .px(10.0)
                .radius(15.0)
                .center()
                .fill(rgba(255, 255, 255, 0.10))
                .hover_fill(rgba(255, 255, 255, 0.18))
                .role("button")
                .label("Skip back 10 seconds")
                .on_press(|s: &mut DesktopState| {
                    seek_active_video_by(s, -10_000);
                })
                .child(text("−10s").font(TYPE_MICRO_CONTROL).color(colors.on_scrim)),
        )
        .child(
            el().key("viewer-audio-play")
                .size(40.0, 40.0)
                .radius(20.0)
                .center()
                .fill(theme.accent_fill)
                .role("button")
                .label(if t.playing {
                    "Pause audio"
                } else {
                    "Play audio"
                })
                .on_press(|s: &mut DesktopState| {
                    toggle_active_video_playback(s);
                })
                .child(
                    text(if t.playing { "❚❚" } else { "▶" })
                        .font(TYPE_BODY_SEMIBOLD)
                        .color(theme.on_accent),
                ),
        )
        .child(
            el().key("viewer-audio-fwd")
                .h(30.0)
                .px(10.0)
                .radius(15.0)
                .center()
                .fill(rgba(255, 255, 255, 0.10))
                .hover_fill(rgba(255, 255, 255, 0.18))
                .role("button")
                .label("Skip forward 10 seconds")
                .on_press(|s: &mut DesktopState| {
                    seek_active_video_by(s, 10_000);
                })
                .child(text("+10s").font(TYPE_MICRO_CONTROL).color(colors.on_scrim)),
        )
        .child(
            text(format!(
                "{} / {}",
                format_timecode(t.pos_ms),
                format_timecode(dur_ms)
            ))
            .key("viewer-audio-timecode")
            .font(TYPE_MICRO_TABULAR)
            .color(colors.text_secondary),
        );
    col()
        .key("viewer-audio-player")
        .w(card_w)
        .padding(16.0)
        .gap(12.0)
        .items_center()
        .radius(14.0)
        .continuous_corners()
        .fill(rgba(20, 20, 26, 0.85))
        .border(1.0, colors.hair)
        .child(waveform)
        .child(controls)
}

/// `MP4 · Video · 1920 × 1080 · 2:30 · 15.6 MB`: everything the file card knows about the file.
fn file_card_details(
    item: &ItemSummary,
    bookmark: Option<&crate::bookmark_preview::BookmarkLookup>,
) -> String {
    let mut parts = Vec::new();
    if !item.ext.is_empty() {
        parts.push(item.ext.to_uppercase());
    }
    parts.push(
        match item.kind {
            MediaKind::Image => "Image",
            MediaKind::AnimatedImage => "Animated",
            MediaKind::Video => "Video",
            MediaKind::Other if is_url_ext(&item.ext) => "Web Bookmark",
            MediaKind::Other if is_audio_ext(&item.ext) => "Audio",
            MediaKind::Other if is_pdf_ext(&item.ext) => "PDF Document",
            MediaKind::Other if is_font_ext(&item.ext) => "Font",
            MediaKind::Other if is_model3d_ext(&item.ext) => "3D Model",
            MediaKind::Other => "File",
        }
        .to_string(),
    );
    if let Some(crate::bookmark_preview::BookmarkLookup::Ready(parsed)) = bookmark {
        parts.push(parsed.host.clone());
    }
    if is_model3d_ext(&item.ext)
        && let Some(meta) = MODEL3D_PREVIEW.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.item_id == item.id)
                .and_then(|s| s.meta.clone())
        })
    {
        parts.push(format!(
            "{} verts",
            format_compact_mesh_count(meta.vertex_count)
        ));
        parts.push(format!(
            "{} tris",
            format_compact_mesh_count(meta.triangle_count)
        ));
    }
    if is_font_ext(&item.ext)
        && let Some(meta) = FONT_PREVIEW.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.item_id == item.id)
                .and_then(|s| s.meta.clone())
        })
    {
        if let Some(family) = meta.family.as_deref().filter(|s| !s.is_empty()) {
            parts.push(family.to_string());
        }
        if let Some(sub) = meta.subfamily.as_deref().filter(|s| !s.is_empty()) {
            parts.push(sub.to_string());
        }
        if meta.glyph_count > 0 {
            parts.push(format!("{} glyphs", meta.glyph_count));
        }
    }
    if is_pdf_ext(&item.ext)
        && let Some(pages) = PDF_PREVIEW.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.item_id == item.id)
                .and_then(|s| s.page_count)
        })
    {
        parts.push(if pages == 1 {
            "1 page".to_string()
        } else {
            format!("{pages} pages")
        });
    }
    if item.width > 0 && item.height > 0 {
        parts.push(format!("{} × {}", item.width, item.height));
    }
    if let Some(ms) = item.duration_ms {
        parts.push(format_timecode(ms));
    }
    parts.push(crate::inspector::format_bytes(item.size_bytes));
    parts.join(" · ")
}

/// Height reserved under the preview for the file name, details, path and buttons.
const FILE_INFO_HEIGHT: f32 = 124.0;
/// Extra bottom room a playing video's floating transport capsule needs (40 pt + margin).
const TRANSPORT_CLEARANCE: f32 = 54.0;

/// Stage preview for a `.url` web bookmark: displays a saved screenshot thumbnail with a
/// bottom domain bar when available, or a clean web bookmark card showing the validated host and
/// URL (with a clear warning if the `.url` uses a disallowed scheme or is locked).
fn bookmark_stage(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    item: &ItemSummary,
    bookmark: &crate::bookmark_preview::BookmarkLookup,
    stage: (f32, f32),
) -> El {
    use crate::bookmark_preview::BookmarkLookup;

    let id = item.id;
    let card_w = (stage.0 - 24.0).clamp(220.0, 560.0);
    let inner_w = (card_w - 40.0).max(140.0);

    if matches!(bookmark, BookmarkLookup::Locked) {
        return col()
            .key("viewer-bookmark-locked")
            .w(card_w)
            .px(20.0)
            .py(28.0)
            .gap(10.0)
            .center()
            .radius(14.0)
            .continuous_corners()
            .fill(rgba(20, 20, 26, 0.88))
            .border(1.0, colors.hair)
            .child(icon(&assets::LOCK, 32.0).color(colors.text_secondary))
            .child(
                text("Unlock this folder to preview or open this bookmark")
                    .key("viewer-bookmark-locked-text")
                    .font(TYPE_BODY_MEDIUM)
                    .color(colors.text_secondary),
            );
    }

    // If a screenshot/preview thumbnail exists alongside the `.url` bookmark, show it cleanly
    // with a floating domain bar underneath.
    if let Some(pixels) = stage_pixels(state, item) {
        let mut frame = el()
            .key("viewer-bookmark-thumb-stage")
            .w(stage.0)
            .h(stage.1)
            .center()
            .on_double_press(move |s: &mut DesktopState, tx: &mut Tx| {
                crate::bookmark_preview::open_bookmark_in_browser(s, tx, id);
            })
            .child(
                el().key("viewer-bookmark-thumb")
                    .w((stage.0 - 24.0).max(160.0))
                    .h((stage.1 - 16.0).max(120.0))
                    .radius(STAGE_RADIUS)
                    .continuous_corners()
                    .clip_rounded(STAGE_RADIUS)
                    .pixels_fit(&pixels, SurfaceFit::Fit),
            );
        if let BookmarkLookup::Ready(parsed) = bookmark {
            frame = frame.child(
                el().key("viewer-bookmark-bar-wrap")
                    .pin(Some(0.0), None, Some(0.0), Some(10.0))
                    .center()
                    .child(
                        row()
                            .key("viewer-bookmark-bar")
                            .h(30.0)
                            .px(12.0)
                            .gap(7.0)
                            .center_y()
                            .radius(15.0)
                            .fill(rgba(14, 14, 18, 0.88))
                            .border(1.0, colors.hair)
                            .child(icon(&assets::GLOBE, 14.0).color(theme.accent))
                            .child(
                                text(parsed.host.clone())
                                    .key("viewer-bookmark-domain")
                                    .font(TYPE_CONTROL_MEDIUM)
                                    .color(colors.on_scrim),
                            ),
                    ),
            );
        }
        return frame;
    }

    let (badge_icon, badge_color, domain_text, detail_line, warning_line) = match bookmark {
        BookmarkLookup::Ready(parsed) => (
            &assets::GLOBE,
            theme.accent,
            parsed.host.clone(),
            Some(parsed.url.clone()),
            None,
        ),
        BookmarkLookup::Invalid(err) => (
            &assets::WARNING_CIRCLE,
            theme.destructive,
            "Unsafe or invalid bookmark".to_string(),
            None,
            Some(err.to_string()),
        ),
        BookmarkLookup::Missing => (
            &assets::GLOBE,
            colors.text_secondary,
            "Web Bookmark".to_string(),
            Some("Shortcut target could not be read from disk".to_string()),
            None,
        ),
        BookmarkLookup::Locked => unreachable!(),
    };

    let mut card = col()
        .key("viewer-bookmark-card")
        .w(card_w)
        .px(22.0)
        .py(26.0)
        .gap(12.0)
        .center()
        .radius(16.0)
        .continuous_corners()
        .linear_gradient(
            std::f32::consts::PI,
            [(0.0, rgba(28, 34, 48, 0.94)), (1.0, rgba(16, 18, 26, 0.94))],
        )
        .border(1.0, rgba(255, 255, 255, 0.14))
        .shadow(10.0, 28.0, colors.shadow)
        .on_double_press(move |s: &mut DesktopState, tx: &mut Tx| {
            crate::bookmark_preview::open_bookmark_in_browser(s, tx, id);
        })
        .child(
            el().key("viewer-bookmark-emblem")
                .size(56.0, 56.0)
                .radius(28.0)
                .center()
                .fill(badge_color.alpha(0.16))
                .border(1.0, badge_color.alpha(0.45))
                .child(icon(badge_icon, 28.0).color(badge_color)),
        )
        .child(
            text(item.name.clone())
                .key("viewer-bookmark-title")
                .font(TYPE_TITLE)
                .color(colors.on_scrim)
                .max_w(inner_w)
                .truncate(),
        )
        .child(
            row()
                .key("viewer-bookmark-domain-pill")
                .h(26.0)
                .px(10.0)
                .gap(6.0)
                .center_y()
                .radius(13.0)
                .fill(rgba(255, 255, 255, 0.08))
                .border(1.0, rgba(255, 255, 255, 0.14))
                .child(icon(badge_icon, 13.0).color(badge_color))
                .child(
                    text(domain_text)
                        .key("viewer-bookmark-domain")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(colors.on_scrim)
                        .max_w((inner_w - 36.0).max(80.0))
                        .truncate(),
                ),
        );

    if let Some(url) = detail_line {
        card = card.child(
            text(url)
                .key("viewer-bookmark-url")
                .font(TYPE_MICRO)
                .color(colors.text_secondary)
                .max_w(inner_w)
                .truncate(),
        );
    }

    if let Some(warning) = warning_line {
        card = card.child(
            row()
                .key("viewer-bookmark-warning")
                .px(12.0)
                .py(8.0)
                .gap(8.0)
                .center_y()
                .radius(8.0)
                .fill(theme.destructive.alpha(0.16))
                .border(1.0, theme.destructive.alpha(0.45))
                .child(icon(&assets::WARNING_CIRCLE, 15.0).color(theme.destructive))
                .child(
                    text(warning)
                        .key("viewer-bookmark-warning-text")
                        .font(crate::theme::TYPE_MICRO_MEDIUM)
                        .color(colors.on_scrim)
                        .max_w((inner_w - 44.0).max(80.0))
                        .truncate(),
                ),
        );
    }

    card
}

/// Stage for a video, PDF, audio clip, web bookmark or any other non-still file: the library
/// preview (the thumbnail, else a format glyph) with a play badge on videos, and beneath it the
/// file's name, details and path plus the prominent open / reveal buttons so any file can be
/// played or opened in one click.
fn file_card(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    item: &ItemSummary,
    stage: (f32, f32),
) -> El {
    let id = item.id;
    let is_bookmark = is_url_ext(&item.ext);
    let bookmark = is_bookmark.then(|| crate::bookmark_preview::lookup_bookmark(state, item));
    let bookmark_locked = matches!(
        bookmark,
        Some(crate::bookmark_preview::BookmarkLookup::Locked)
    );
    let path = if bookmark_locked {
        None
    } else {
        state.viewer_photo_path(id)
    };
    // The video transport capsule floats over the bottom of the stage: keep the buttons clear.
    let clearance = if item.kind == MediaKind::Video && !state.viewer_chrome_hidden {
        TRANSPORT_CLEARANCE
    } else {
        0.0
    };
    let preview_stage = (stage.0, (stage.1 - FILE_INFO_HEIGHT - clearance).max(120.0));

    let mut preview = if let Some(ref bm) = bookmark {
        el().key("viewer-file-preview")
            .w(preview_stage.0)
            .h(preview_stage.1)
            .center()
            .child(bookmark_stage(
                state,
                theme,
                colors,
                item,
                bm,
                preview_stage,
            ))
    } else if is_audio_ext(&item.ext) {
        el().key("viewer-file-preview")
            .w(preview_stage.0)
            .h(preview_stage.1)
            .center()
            .child(audio_stage(state, theme, colors, item, preview_stage))
    } else if is_pdf_ext(&item.ext) {
        let pdf_info = PDF_PREVIEW.with(|slot| {
            let guard = slot.borrow();
            guard.as_ref().filter(|s| s.item_id == item.id).map(|s| {
                let state = s.pages.get(&s.current_page).cloned();
                (s.current_page, s.page_count, state)
            })
        });
        let mut box_el = el()
            .key("viewer-file-preview")
            .w(preview_stage.0)
            .h(preview_stage.1)
            .center();
        let mut show_nav = false;
        let mut is_loading = false;
        if let Some((cur, total, ref page_state)) = pdf_info {
            match page_state {
                Some(PdfPageState::Ready(page_px)) => {
                    box_el = box_el.child(
                        el().key("viewer-pdf-page")
                            .w(preview_stage.0)
                            .h(preview_stage.1)
                            .pixels_fit(page_px, SurfaceFit::Fit),
                    );
                    show_nav = total.unwrap_or(1) > 1;
                }
                None | Some(PdfPageState::Loading(_)) => {
                    is_loading = true;
                    show_nav = total.unwrap_or(1) > 1;
                    box_el = box_el.child(media_box(
                        "viewer-media",
                        state,
                        colors,
                        Some(item),
                        preview_stage,
                    ));
                }
                Some(PdfPageState::Failed) => {
                    show_nav = total.unwrap_or(1) > 1;
                    box_el = box_el.child(media_box(
                        "viewer-media",
                        state,
                        colors,
                        Some(item),
                        preview_stage,
                    ));
                    if !state.viewer_chrome_hidden {
                        box_el = box_el.child(
                            el().key("viewer-pdf-error-wrap")
                                .pin(Some(0.0), Some(10.0), Some(0.0), None)
                                .center()
                                .child(
                                    row()
                                        .key("viewer-pdf-error")
                                        .h(30.0)
                                        .px(10.0)
                                        .gap(8.0)
                                        .center_y()
                                        .radius(15.0)
                                        .fill(rgba(14, 14, 18, 0.88))
                                        .border(1.0, colors.hair)
                                        .child(
                                            text(format!("Couldn't render page {cur}"))
                                                .font(TYPE_MICRO_CONTROL)
                                                .color(colors.text_secondary),
                                        )
                                        .child(
                                            el().key("viewer-pdf-retry")
                                                .h(22.0)
                                                .px(8.0)
                                                .radius(11.0)
                                                .center()
                                                .hover_fill(rgba(255, 255, 255, 0.14))
                                                .role("button")
                                                .label("Retry rendering page")
                                                .on_press(|s: &mut DesktopState| {
                                                    retry_pdf_page(s);
                                                })
                                                .child(
                                                    text("Retry")
                                                        .font(TYPE_MICRO_CONTROL)
                                                        .color(colors.on_scrim),
                                                ),
                                        ),
                                ),
                        );
                    }
                }
            }
            if is_loading && !state.viewer_chrome_hidden {
                box_el = box_el.child(
                    el().key("viewer-pdf-loading-wrap")
                        .pin(Some(0.0), Some(10.0), Some(0.0), None)
                        .center()
                        .child(
                            row()
                                .key("viewer-pdf-loading")
                                .h(26.0)
                                .px(10.0)
                                .center_y()
                                .radius(13.0)
                                .fill(rgba(14, 14, 18, 0.82))
                                .border(1.0, colors.hair)
                                .child(
                                    text(format!("Rendering page {cur}…"))
                                        .font(TYPE_MICRO_CONTROL)
                                        .color(colors.text_secondary),
                                ),
                        ),
                );
            }
        } else {
            box_el = box_el.child(media_box(
                "viewer-media",
                state,
                colors,
                Some(item),
                preview_stage,
            ));
        }
        if let Some((cur, Some(total), _)) = pdf_info
            && show_nav
        {
            box_el = box_el.child(
                el().key("viewer-pdf-nav-wrap")
                    .pin(Some(0.0), None, Some(0.0), Some(10.0))
                    .center()
                    .child(
                        row()
                            .key("viewer-pdf-nav")
                            .h(32.0)
                            .px(10.0)
                            .gap(8.0)
                            .center_y()
                            .radius(16.0)
                            .fill(rgba(14, 14, 18, 0.82))
                            .border(1.0, colors.hair)
                            .child(
                                el().key("viewer-pdf-prev")
                                    .h(24.0)
                                    .px(6.0)
                                    .radius(6.0)
                                    .center()
                                    .hover_fill(rgba(255, 255, 255, 0.14))
                                    .role("button")
                                    .label("Previous page")
                                    .on_press(|s: &mut DesktopState| step_pdf_page(s, -1))
                                    .child(text("‹").font(TYPE_BODY_MEDIUM).color(colors.on_scrim)),
                            )
                            .child(
                                text(format!("Page {cur} / {total}"))
                                    .key("viewer-pdf-page-label")
                                    .font(TYPE_MICRO_TABULAR)
                                    .color(colors.on_scrim),
                            )
                            .child(
                                el().key("viewer-pdf-next")
                                    .h(24.0)
                                    .px(6.0)
                                    .radius(6.0)
                                    .center()
                                    .hover_fill(rgba(255, 255, 255, 0.14))
                                    .role("button")
                                    .label("Next page")
                                    .on_press(|s: &mut DesktopState| step_pdf_page(s, 1))
                                    .child(text("›").font(TYPE_BODY_MEDIUM).color(colors.on_scrim)),
                            ),
                    ),
            );
        }
        box_el
    } else if is_font_ext(&item.ext) {
        let font_info = FONT_PREVIEW.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.item_id == item.id)
                .map(|s| (s.sample.clone(), s.render.clone()))
        });
        let sample_bar_h = if state.viewer_chrome_hidden {
            0.0
        } else {
            42.0
        };
        let img_h = (preview_stage.1 - sample_bar_h).max(96.0);
        let img_stage = (preview_stage.0, img_h);
        let specimen_box = match font_info {
            Some((_, PreviewRenderState::Ready(ref px))) => el()
                .key("viewer-font-specimen")
                .w(img_stage.0)
                .h(img_stage.1)
                .pixels_fit(px, SurfaceFit::Fit),
            _ => media_box("viewer-media", state, colors, Some(item), img_stage),
        };
        let mut wrap = col()
            .key("viewer-file-preview")
            .w(preview_stage.0)
            .h(preview_stage.1)
            .gap(8.0)
            .items_center()
            .justify_center()
            .child(specimen_box);
        if !state.viewer_chrome_hidden {
            let bar_w = (preview_stage.0 - 24.0).clamp(240.0, 560.0);
            let preset_chip = |key: &'static str, label: &'static str, value: &'static str| {
                let active = state.viewer_font_sample_edit.text.trim() == value;
                el().key(key)
                    .h(24.0)
                    .px(8.0)
                    .radius(6.0)
                    .center()
                    .fill(if active {
                        rgba(255, 255, 255, 0.18)
                    } else {
                        rgba(255, 255, 255, 0.06)
                    })
                    .hover_fill(rgba(255, 255, 255, 0.16))
                    .role("button")
                    .label(format!("Preview {label}"))
                    .on_press(move |s: &mut DesktopState| {
                        s.viewer_font_sample_edit = TextEdit::new(value);
                    })
                    .child(text(label).font(TYPE_MICRO_CONTROL).color(colors.on_scrim))
            };
            wrap = wrap.child(
                row()
                    .key("viewer-font-sample-bar")
                    .w(bar_w)
                    .h(34.0)
                    .px(8.0)
                    .gap(6.0)
                    .center_y()
                    .radius(10.0)
                    .fill(rgba(14, 14, 18, 0.86))
                    .border(1.0, colors.hair)
                    .child(
                        text_input(&state.viewer_font_sample_edit, TYPE_CONTROL_MEDIUM)
                            .key("viewer-font-sample-input")
                            .single_line()
                            .max_len(120)
                            .h(24.0)
                            .grow(1.0)
                            .min_w(0.0)
                            .align_y(Align::Center)
                            .fill(rgba(255, 255, 255, 0.06))
                            .radius(6.0)
                            .px(8.0)
                            .focusable(true)
                            .label("Custom font preview text")
                            .placeholder("Type to preview glyphs…", colors.text_secondary)
                            .color(colors.on_scrim)
                            .caret_color(theme.accent)
                            .on_edit(|s: &mut DesktopState| &mut s.viewer_font_sample_edit),
                    )
                    .child(preset_chip("viewer-font-preset-default", "Specimen", ""))
                    .child(preset_chip(
                        "viewer-font-preset-pangram",
                        "Pangram",
                        "Sphinx of black quartz, judge my vow.",
                    ))
                    .child(preset_chip(
                        "viewer-font-preset-numerals",
                        "0–9",
                        "0123456789 $99.95 #2026",
                    )),
            );
        }
        wrap
    } else if is_model3d_ext(&item.ext) {
        let model_info = MODEL3D_PREVIEW.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.item_id == item.id)
                .map(|s| (s.meta.clone(), s.render.clone()))
        });
        let ctrl_bar_h = if state.viewer_chrome_hidden {
            0.0
        } else {
            42.0
        };
        let img_h = (preview_stage.1 - ctrl_bar_h).max(96.0);
        let img_stage = (preview_stage.0, img_h);
        let mut stage_box = el()
            .key("viewer-model3d-stage")
            .w(img_stage.0)
            .h(img_stage.1)
            .center();
        match model_info {
            Some((_, PreviewRenderState::Ready(ref px))) => {
                stage_box = stage_box.child(
                    el().key("viewer-model3d-preview")
                        .w(img_stage.0)
                        .h(img_stage.1)
                        .pixels_fit(px, SurfaceFit::Fit),
                );
            }
            _ => {
                stage_box = stage_box.child(media_box(
                    "viewer-media",
                    state,
                    colors,
                    Some(item),
                    img_stage,
                ));
            }
        }
        if !state.viewer_chrome_hidden
            && let Some((Some(ref meta), _)) = model_info
        {
            let badge = format!(
                "{} · {} verts · {} tris{}",
                meta.format.label(),
                format_compact_mesh_count(meta.vertex_count),
                format_compact_mesh_count(meta.triangle_count),
                if meta.truncated { " (capped)" } else { "" },
            );
            stage_box = stage_box.child(
                el().key("viewer-model3d-stats")
                    .pin(Some(12.0), Some(10.0), None, None)
                    .h(24.0)
                    .px(9.0)
                    .radius(12.0)
                    .center()
                    .fill(rgba(14, 14, 18, 0.82))
                    .border(1.0, colors.hair)
                    .child(
                        text(badge)
                            .font(TYPE_MICRO_TABULAR)
                            .color(colors.text_secondary),
                    ),
            );
        }
        let mut wrap = col()
            .key("viewer-file-preview")
            .w(preview_stage.0)
            .h(preview_stage.1)
            .gap(8.0)
            .items_center()
            .justify_center()
            .child(stage_box);
        if !state.viewer_chrome_hidden {
            let orbit_btn = |key: &'static str,
                             glyph: &'static str,
                             aria: &'static str,
                             d_az: f32,
                             d_el: f32| {
                el().key(key)
                    .h(24.0)
                    .px(7.0)
                    .radius(6.0)
                    .center()
                    .fill(rgba(255, 255, 255, 0.06))
                    .hover_fill(rgba(255, 255, 255, 0.16))
                    .role("button")
                    .label(aria)
                    .on_press(move |s: &mut DesktopState| s.orbit_viewer_model3d(d_az, d_el))
                    .child(text(glyph).font(TYPE_MICRO_CONTROL).color(colors.on_scrim))
            };
            let view_preset = |key: &'static str, label: &'static str, az: f32, el_deg: f32| {
                let active = (state.viewer_model3d_azimuth - az).abs() < 1.0
                    && (state.viewer_model3d_elevation - el_deg).abs() < 1.0;
                el().key(key)
                    .h(24.0)
                    .px(8.0)
                    .radius(6.0)
                    .center()
                    .fill(if active {
                        rgba(255, 255, 255, 0.18)
                    } else {
                        rgba(255, 255, 255, 0.06)
                    })
                    .hover_fill(rgba(255, 255, 255, 0.16))
                    .role("button")
                    .label(format!("3D view {label}"))
                    .on_press(move |s: &mut DesktopState| {
                        s.viewer_model3d_azimuth = az;
                        s.viewer_model3d_elevation = el_deg;
                    })
                    .child(text(label).font(TYPE_MICRO_CONTROL).color(colors.on_scrim))
            };
            let wire_on = state.viewer_model3d_wireframe;
            let iso = phoenix_media::model3d::CameraView::iso();
            let front = phoenix_media::model3d::CameraView::front();
            let side = phoenix_media::model3d::CameraView::side();
            let top = phoenix_media::model3d::CameraView::top();
            wrap = wrap.child(
                row()
                    .key("viewer-model3d-controls")
                    .h(34.0)
                    .px(8.0)
                    .gap(5.0)
                    .center_y()
                    .radius(10.0)
                    .fill(rgba(14, 14, 18, 0.86))
                    .border(1.0, colors.hair)
                    .child(orbit_btn(
                        "viewer-model3d-orbit-left",
                        "◀",
                        "Orbit left",
                        -30.0,
                        0.0,
                    ))
                    .child(orbit_btn(
                        "viewer-model3d-orbit-right",
                        "▶",
                        "Orbit right",
                        30.0,
                        0.0,
                    ))
                    .child(orbit_btn(
                        "viewer-model3d-orbit-up",
                        "▲",
                        "Orbit up",
                        0.0,
                        20.0,
                    ))
                    .child(orbit_btn(
                        "viewer-model3d-orbit-down",
                        "▼",
                        "Orbit down",
                        0.0,
                        -20.0,
                    ))
                    .child(view_preset(
                        "viewer-model3d-preset-iso",
                        "Iso",
                        iso.azimuth_deg,
                        iso.elevation_deg,
                    ))
                    .child(view_preset(
                        "viewer-model3d-preset-front",
                        "Front",
                        front.azimuth_deg,
                        front.elevation_deg,
                    ))
                    .child(view_preset(
                        "viewer-model3d-preset-side",
                        "Side",
                        side.azimuth_deg,
                        side.elevation_deg,
                    ))
                    .child(view_preset(
                        "viewer-model3d-preset-top",
                        "Top",
                        top.azimuth_deg,
                        top.elevation_deg,
                    ))
                    .child(
                        el().key("viewer-model3d-wireframe")
                            .h(24.0)
                            .px(8.0)
                            .radius(6.0)
                            .center()
                            .fill(if wire_on {
                                rgba(110, 204, 255, 0.24)
                            } else {
                                rgba(255, 255, 255, 0.06)
                            })
                            .hover_fill(rgba(255, 255, 255, 0.16))
                            .role("button")
                            .label("Toggle wireframe shading")
                            .on_press(|s: &mut DesktopState| {
                                s.viewer_model3d_wireframe = !s.viewer_model3d_wireframe;
                            })
                            .child(
                                text(if wire_on { "Wire" } else { "Shaded" })
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(colors.on_scrim),
                            ),
                    )
                    .child(
                        el().key("viewer-model3d-reset")
                            .h(24.0)
                            .px(8.0)
                            .radius(6.0)
                            .center()
                            .fill(rgba(255, 255, 255, 0.06))
                            .hover_fill(rgba(255, 255, 255, 0.16))
                            .role("button")
                            .label("Reset 3D camera")
                            .on_press(|s: &mut DesktopState| s.reset_viewer_model3d_camera())
                            .child(
                                text("Reset")
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(colors.on_scrim),
                            ),
                    ),
            );
        }
        wrap
    } else if item.ext.eq_ignore_ascii_case("funscript")
        && crate::funscript::enabled(state)
        && let Some(ref script_path) = path
    {
        crate::funscript::ui::file_preview(state, script_path, theme, preview_stage)
    } else {
        el().key("viewer-file-preview")
            .w(preview_stage.0)
            .h(preview_stage.1)
            .center()
            .child(media_box(
                "viewer-media",
                state,
                colors,
                Some(item),
                preview_stage,
            ))
    };
    if item.kind == MediaKind::Video && state.scrub.viewer_frame(item.id).is_some() {
        // A real frame of the video over the poster; it follows the transport position.
        preview = preview.child(
            el().key("viewer-scrub-frame")
                .w(preview_stage.0)
                .h(preview_stage.1)
                .pixels_fit(&state.scrub.viewer_display, SurfaceFit::Fit),
        );
    }
    if item.kind == MediaKind::Video {
        preview = preview.child(
            el().key("viewer-file-play-badge")
                .size(44.0, 44.0)
                .radius(22.0)
                .center()
                .fill(rgba(0, 0, 0, 0.55))
                .border(1.0, colors.hair)
                .child(icon(&assets::PLAY_FILLED, 20.0).color(colors.on_scrim)),
        );
    }

    let width = (stage.0 - 24.0).clamp(160.0, 560.0);
    let inner_w = (width - 36.0).max(120.0);
    let mut info = col()
        .key("viewer-file-info")
        .w(width)
        .px(18.0)
        .py(14.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(rgba(14, 14, 18, 0.86))
        .border(1.0, rgba(255, 255, 255, 0.12))
        .shadow(8.0, 24.0, colors.shadow)
        .gap(ui::GAP_INLINE)
        .items_center()
        .child(
            text(item.name.clone())
                .key("viewer-file-name")
                .font(TYPE_TITLE)
                .color(colors.on_scrim)
                .max_w(inner_w)
                .truncate(),
        )
        .child(
            text(file_card_details(item, bookmark.as_ref()))
                .key("viewer-file-details")
                .font(TYPE_META)
                .color(colors.text_secondary)
                .max_w(inner_w)
                .truncate(),
        );
    if let Some(path) = &path {
        info = info.child(
            text(path.display().to_string())
                .key("viewer-file-path")
                .font(TYPE_MICRO)
                .color(colors.text_secondary)
                .max_w(inner_w)
                .truncate(),
        );
    }
    info = info.child(
        row()
            .key("viewer-file-actions")
            .gap(ui::GAP_ROW)
            .pt(4.0)
            .center_y()
            .child(file_card_button(
                "viewer-open-player",
                open_button_label(item),
                &assets::EXTERNAL_LINK,
                true,
                theme,
                colors,
                move |state: &mut DesktopState, tx: &mut Tx| open_item_external(state, tx, id),
            ))
            .child(file_card_button(
                "viewer-reveal-file",
                REVEAL_LABEL,
                &assets::FOLDER_OPEN,
                false,
                theme,
                colors,
                move |state: &mut DesktopState, tx: &mut Tx| reveal_item(state, tx, id),
            )),
    );

    col()
        .key("viewer-file-card")
        .w_full()
        .h_full()
        .pb(clearance)
        .gap(ui::GAP_INLINE)
        .center()
        .child(preview)
        .child(info)
}

/// A 32 pt text button of the file card: filled accent when primary, quiet glass otherwise.
fn file_card_button(
    key: &'static str,
    label: &'static str,
    glyph: &'static Icon,
    primary: bool,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    let accent = theme.accent_fill;
    let ink = if primary {
        theme.on_accent
    } else {
        colors.on_scrim
    };
    row()
        .key(key)
        .h(32.0)
        .px(14.0)
        .gap(7.0)
        .radius(ui::RADIUS_SMALL)
        .center_y()
        .role("button")
        .label(label)
        .focusable(true)
        .fill(if primary { accent } else { ACTION_FILL })
        .hover_fill(if primary {
            theme.action_hover()
        } else {
            colors.hover
        })
        .border(1.0, if primary { accent } else { ACTION_BORDER })
        .on_press(on_press)
        .child(icon(glyph, 15.0).color(ink))
        .child(text(label).font(TYPE_CONTROL_MEDIUM).color(ink))
}

/// The cell the stage's media box is fitted into: the whole stage, or one half of it while the
/// comparator is open (minus the pane's caption row and Exit-compare footer).
fn stage_cell(state: &DesktopState, stage: (f32, f32)) -> (f32, f32) {
    if state.viewer_compare_item.is_some() {
        (
            (stage.0 * 0.5 - STAGE_GAP * 0.5).max(0.0),
            (stage.1 - COMPARE_FOOTER).max(0.0),
        )
    } else {
        stage
    }
}

/// Side-by-side comparator: both images share the stage at the same zoom, each labelled, with a
/// compact way out. This is the native equivalent of `eagle-plugin-image-comparator`.
fn compare_stage(
    state: &DesktopState,
    colors: &ViewerColors,
    primary: &ItemSummary,
    other: &ItemSummary,
    stage: (f32, f32),
) -> El {
    let pane_stage = stage_cell(state, stage);
    col()
        .key("viewer-compare-stage")
        .w_full()
        .h_full()
        .child(
            row()
                .key("viewer-compare-row")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(STAGE_GAP)
                .items_center()
                .child(compare_pane(
                    "viewer-compare-primary",
                    "viewer-media",
                    primary,
                    state,
                    colors,
                    pane_stage,
                ))
                .child(compare_pane(
                    "viewer-compare-secondary",
                    "viewer-compare-media",
                    other,
                    state,
                    colors,
                    pane_stage,
                )),
        )
        .child(
            row()
                .key("viewer-compare-bar")
                .w_full()
                .justify_center()
                .pt(8.0)
                .child(
                    el().key("viewer-compare-exit")
                        .h(24.0)
                        .px(10.0)
                        .radius(ui::RADIUS_PANEL)
                        .center()
                        .role("button")
                        .label(state.tr("viewer.exit_compare"))
                        .focusable(true)
                        .fill(rgba(20, 22, 29, 0.76))
                        .hover_fill(rgba(30, 33, 42, 0.88))
                        .border(1.0, rgba(255, 255, 255, 0.16))
                        .child(
                            text(state.tr("viewer.exit_compare"))
                                .font(TYPE_MICRO_CONTROL)
                                .color(colors.on_scrim),
                        )
                        .on_press(|state: &mut DesktopState| state.viewer_compare_item = None),
                ),
        )
}

/// One labelled half of the comparator: the photo plus its name and dimensions.
fn compare_pane(
    key: &'static str,
    media_key: &'static str,
    item: &ItemSummary,
    state: &DesktopState,
    colors: &ViewerColors,
    stage: (f32, f32),
) -> El {
    let pane = col()
        .key(key)
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .gap(ui::GAP_INLINE)
        .center()
        .child(media_box(media_key, state, colors, Some(item), stage))
        .child(
            row()
                .key(format!("{key}-caption"))
                .w_full()
                .justify_center()
                .child(
                    row()
                        .px(8.0)
                        .py(2.0)
                        .radius(10.0)
                        .fill(rgba(14, 14, 18, 0.86))
                        .child(
                            text(format!("{} · {} × {}", item.name, item.width, item.height))
                                .key(format!("{key}-label"))
                                .font(TYPE_MICRO)
                                .color(colors.on_scrim)
                                .truncate(),
                        ),
                ),
        );
    crate::grid::viewer_item_menu(pane, item)
}

/// The media box itself: the item's full-resolution photo (or a palette placeholder) that zoom
/// scales and pan offsets.
fn media_box(
    key: &'static str,
    state: &DesktopState,
    colors: &ViewerColors,
    active: Option<&ItemSummary>,
    stage: (f32, f32),
) -> El {
    if key == "viewer-media"
        && let Some(item) = active
        && let Some(cropping) = edit::crop_media(state, colors, item)
    {
        return cropping;
    }
    let ratio = active.map_or(2.0 / 3.0, |item| stage_ratio(state, item));
    let zoom = clamp_zoom(state.viewer_zoom);
    let pan = clamp_pan(state.viewer_pan, zoom, stage);
    let stops = active.map_or_else(|| palette_stops_for(0), palette_stops);
    let photo = active.and_then(|item| stage_pixels(state, item));
    let has_photo = photo.is_some();

    let mut media = el()
        .key(key)
        .aspect_fit(ratio)
        .radius(STAGE_RADIUS)
        .continuous_corners()
        .clip_rounded(STAGE_RADIUS)
        .fill(colors.cell)
        .border(1.0, edit::media_border(state))
        .shadow(24.0, 64.0, rgba(0, 0, 0, 0.62))
        .shadow(4.0, 14.0, rgba(0, 0, 0, 0.42))
        .center()
        .scale(zoom)
        .offset(pan.0, pan.1)
        .instant_changes()
        .on_press(|state: &mut DesktopState, tx: &mut Tx| {
            if state.viewer_tap.press(crate::tap_debounce::mono_s()) {
                tx.wake_after(crate::tap_debounce::TAP_WINDOW);
            }
        })
        .on_drag(move |state: &mut DesktopState, drag: &mut Drag, tx| {
            // Rune reports the click count on pointer down. Zoom immediately on the
            // second down (anchored on the clicked location) and let the same drag pan, without
            // waiting for its release.
            if drag.phase == Phase::Down
                && let Some(restore) = state.viewer_tap.down(drag.clicks)
            {
                if restore {
                    state.viewer_chrome_hidden = !state.viewer_chrome_hidden;
                }
                let (next_zoom, next_pan) = double_click_zoom(
                    state.viewer_zoom,
                    state.viewer_pan,
                    (drag.x, drag.y),
                    (drag.w, drag.h),
                    stage,
                );
                state.viewer_zoom = next_zoom;
                state.viewer_pan = next_pan;
                tx.instant();
            }
            pan_drag(state, drag, stage);
        });
    if state.viewer_opened_by_pointer
        && !state.viewer_loupe_active
        && zoom == 1.0
        && key == "viewer-media"
        && let Some(item) = active
    {
        media = media
            .matched(format!("viewer-hero-{}", item.id.0))
            .matched_motion(ui::APPEAR);
    }
    if let Some(pixels) = photo {
        let fitted_w = fit_extent(ratio, stage);
        let fitted = (fitted_w, if ratio > 0.0 { fitted_w / ratio } else { 0.0 });
        let (next_media, grayscale_pending) =
            edit::with_background_status(media, state, colors, Some(&pixels), fitted);
        media = next_media;
        if grayscale_pending && !state.viewer_chrome_hidden {
            media = media.child(
                el().key(format!("{key}-grayscale-pending-wrap"))
                    .pin(Some(0.0), Some(12.0), Some(0.0), None)
                    .center()
                    .child(
                        row()
                            .key(format!("{key}-grayscale-pending"))
                            .h(26.0)
                            .px(10.0)
                            .center_y()
                            .radius(13.0)
                            .fill(rgba(14, 14, 18, 0.82))
                            .border(1.0, colors.hair)
                            .child(
                                text("Converting to grayscale…")
                                    .font(TYPE_MICRO_CONTROL)
                                    .color(colors.text_secondary),
                            ),
                    ),
            );
        }
        if state.viewer_edit.eyedropper
            && key == "viewer-media"
            && let Some(item) = active
        {
            media = edit::with_eyedropper(media, item.id, Some(pixels));
        }
    } else {
        media = media.linear_gradient(PI, stops);
    }

    if let Some(item) = active {
        // The monogram only stands in for a photo that is not drawn.
        if !has_photo {
            media = media.child(monogram(item, colors));
        }
    } else {
        media = media.child(
            text("No item selected")
                .key("viewer-empty")
                .font(TYPE_TITLE)
                .color(colors.on_scrim),
        );
    }
    media
}

/// Keep the matching grid tile on screen while the original loads. Apply
/// the same edit at both sizes so rotation, flip and crop never flash back.
fn stage_pixels(state: &DesktopState, item: &ItemSummary) -> Option<rune::Pixels> {
    // A video, PDF, bookmark or audio file has no still to decode: the stage shows its library
    // thumbnail when one exists (skipping `.url` text files themselves).
    if is_file_card_kind(item.kind) {
        return state
            .item_media_paths
            .get(&item.id)
            .filter(|(thumb_path, _)| !crate::bookmark_preview::path_is_url_file(thumb_path))
            .and_then(|(thumb_path, variant)| {
                if *variant == 0 {
                    assets::load_tile_async(thumb_path, state.waker.clone())
                } else {
                    assets::load_framed_pixels(thumb_path, *variant)
                }
            });
    }
    let path = state.viewer_photo_path(item.id);
    let edit = edit::view_edit(state, item);
    if state.live_library.is_none() {
        let path = path?;
        if uses_framed_variant(state, item) {
            return assets::load_framed_pixels(&path, pose_variant(state, item));
        }
        return assets::load_edited_pixels(&path, edit);
    }
    if let Some(path) = &path {
        let full = match state.waker.clone() {
            Some(wake)
                if state.viewer_edit.pending_crop == Some(item.id) && edit.crop.is_some() =>
            {
                // Reserve the full-frame budget for the uncropped source. Re-pinning the
                // existing crop on each paint can starve that decode on large originals.
                let whole = phoenix_core::ItemEdit { crop: None, ..edit };
                assets::load_edited_pixels_async(path, whole, Some(wake));
                assets::load_edited_pixels_cached(path, edit)
            }
            Some(wake) if state.viewer_compare_item.is_some() => {
                assets::load_comparison_async(path, edit, wake)
            }
            wake => assets::load_edited_pixels_async(path, edit, wake),
        };
        if full.is_some() {
            return full;
        }
    }
    let (thumb, _) = state.item_media_paths.get(&item.id)?;
    if edit.is_identity()
        && let Some(pixels) = assets::load_cover_cached(thumb)
    {
        return Some(pixels);
    }
    // A large original can double as its own thumbnail. Do not start
    // another full decode on the same file just to produce a fallback.
    if path.as_ref() == Some(thumb) {
        return assets::load_edited_tile_cached(thumb, edit);
    }
    assets::load_edited_tile_async(thumb, edit, state.waker.clone())
}

/// The framed pose crop the window asks for (`0` = the whole photo).
fn pose_variant(state: &DesktopState, item: &ItemSummary) -> u8 {
    state
        .item_media_paths
        .get(&item.id)
        .map_or(0, |(_, variant)| *variant)
}

/// Whether the stage draws a demo fixture's framed pose variant instead of the real original.
/// Those crops are pre-rotated, so the viewer's own rotation and flip do not apply to them.
fn uses_framed_variant(state: &DesktopState, item: &ItemSummary) -> bool {
    state.live_library.is_none() && pose_variant(state, item) > 0
}

/// Aspect ratio (width / height) for the stage fit: the picture as displayed, so a quarter-turn
/// swaps the axes and a crop narrows them. A malformed size falls back to 2:3.
fn stage_ratio(state: &DesktopState, item: &ItemSummary) -> f32 {
    let (w, h) = edit::view_dims(state, item);
    if w > 0 && h > 0 {
        w as f32 / h as f32
    } else {
        2.0 / 3.0
    }
}

/// Muted placeholder shown in place of a decoded image: the item's initial for a photo, a
/// format glyph with the extension for a video, document or audio file.
fn monogram(item: &ItemSummary, colors: &ViewerColors) -> El {
    if is_file_card_kind(item.kind) {
        let label = if item.ext.is_empty() {
            "FILE".to_string()
        } else {
            item.ext.to_uppercase()
        };
        return col()
            .key("viewer-monogram")
            .gap(ui::GAP_ROW)
            .items_center()
            .child(
                icon(crate::inspector::format_icon(item.kind, &item.ext), 48.0)
                    .color(colors.text_secondary),
            )
            .child(
                text(label)
                    .font(TYPE_MICRO_CONTROL)
                    .color(colors.text_secondary),
            );
    }
    let glyph = item
        .name
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "#".to_string());
    text(glyph)
        .key("viewer-monogram")
        .font(TYPE_TITLE)
        .color(colors.on_scrim)
}

/// Drag-to-pan: a press anchors the current offset, moves clamp against the stage, release
/// clears the anchor.
fn pan_drag(state: &mut DesktopState, drag: &mut Drag, stage: (f32, f32)) {
    match drag.phase {
        Phase::Down => PAN_ANCHOR.with(|anchor| anchor.set(Some(state.viewer_pan))),
        Phase::Move => {
            let anchor = PAN_ANCHOR.with(Cell::get).unwrap_or(state.viewer_pan);
            state.viewer_pan = clamp_pan(
                (anchor.0 + drag.dx, anchor.1 + drag.dy),
                state.viewer_zoom,
                stage,
            );
        }
        Phase::Up => PAN_ANCHOR.with(|anchor| anchor.set(None)),
    }
}

/// Crisp docked desktop top bar (`TOOLBAR_HEIGHT`, 42 pt): close, title/metadata, the viewing
/// tools and the zoom group, all on the shared window chrome centre line. A docked inspector
/// shortens the bar so its own header continues the same hairline. `(lead, trail)` is the
/// room reserved for the window's own controls on the left and right.
#[allow(clippy::too_many_arguments)]
fn top_bar(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    active: Option<&ItemSummary>,
    index: Option<usize>,
    stage: (f32, f32),
    inspector_open: bool,
    fullscreen: bool,
    detached: bool,
    scale: f32,
    (lead, trail): (f32, f32),
) -> El {
    let title = active.map_or("Viewer", |item| item.name.as_str());
    let meta = active.map_or_else(
        || "No item selected".to_string(),
        |item| item_meta(state, item, index, state.store.len()),
    );
    let right_edge = if inspector_open {
        state.inspector_width
    } else {
        0.0
    };

    row()
        .key("viewer-top-bar")
        .transition_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .pin(Some(0.0), Some(0.0), Some(right_edge), None)
        .h(TOP_BAR_HEIGHT)
        .pl(12.0 + lead)
        .pr(12.0 + trail)
        .gap(ui::GAP_ROW)
        .center_y()
        .fill(rgba(21, 21, 23, 0.94))
        // The bar is the viewer's titlebar band: empty space moves the window (the controls
        // keep their presses), and `lead` / `trail` keep them clear of Rune's native OS window
        // controls (minimize / maximize / close). IMPORTANT: do NOT call `.raise()` here —
        // raised elements paint above Rune's `rune-caption` window controls and would cover them!
        .window_drag()
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(255, 255, 255, 0.08))
        .corners([0.0; 4])
        .child(close_button(theme, colors, fullscreen, detached))
        .child(
            col()
                .key("viewer-title-group")
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .justify_center()
                .child(
                    text(title)
                        .key("viewer-title")
                        .min_w(0.0)
                        .w_full()
                        .help(title.to_string())
                        .font(TYPE_BODY_SEMIBOLD)
                        .color(theme.glass_text_primary)
                        .truncate(),
                )
                .child(
                    text(meta)
                        .key("viewer-meta")
                        .w_full()
                        .min_w(0.0)
                        .font(ui::TYPE_MICRO_TABULAR)
                        .color(colors.text_secondary)
                        .truncate(),
                ),
        )
        .child(view_actions(
            state,
            theme,
            colors,
            active,
            fullscreen,
            detached,
            (stage.0 - lead - trail) < 920.0,
        ))
        .children(image_tools_apply(active).then(|| loupe_toggle_button(state, theme, colors)))
        .children(
            image_tools_apply(active)
                .then(|| zoom_group(state, theme, colors, stage, active, scale)),
        )
}

/// All three surfaces can show the same item at once. Route gestures and fullscreen
/// requests through the surface that rendered the control, never the shared open flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewerSurface {
    Lightbox,
    Pane,
    Detached,
}

impl ViewerSurface {
    fn toggle_video_fullscreen(self, state: &mut DesktopState, tx: &mut Tx, fullscreen: bool) {
        let next = !fullscreen;
        match self {
            Self::Pane => {
                state.viewer_open = true;
                state.viewer_opened_by_pointer = false;
            }
            Self::Detached => {
                state.detached_viewer_fullscreen = next;
                crate::window_pin::set_detached_full_screen(tx, next);
            }
            Self::Lightbox => {
                state.viewer_fullscreen = next;
                state.viewer_chrome_hidden = next;
                crate::window_pin::set_full_screen(tx, next);
            }
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Lightbox => 0,
            Self::Pane => 1,
            Self::Detached => 2,
        }
    }
}

/// Padding around the docked pane's stage.
const PANE_STAGE_PAD: f32 = 8.0;
/// Lens side for the circle and the precision squircle.
const LOUPE_LENS_CIRCLE: f32 = 220.0;
const LOUPE_LENS_SQUARE: f32 = 240.0;
/// Gap the lens keeps from the stage edges.
const LOUPE_EDGE_GAP: f32 = 4.0;
/// How far past the photo the pointer may go before the lens hides.
const LOUPE_SLACK: f32 = 24.0;

/// Everything the loupe maths needs about one stage, captured at build time so the pointer
/// handler can place the lens without touching state the view reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LoupeGeom {
    /// Stage content size in points.
    stage: (f32, f32),
    /// Offset from the stage element's origin to its content box (the docked pane pads by 8).
    origin: (f32, f32),
    /// Photo rect inside the content box: x, y, w, h.
    img: (f32, f32, f32, f32),
    /// Lens side in points.
    lens: f32,
    /// Loupe magnification over the on-screen photo.
    mag: f32,
}

/// Where the lens and its magnified pixels go for one cursor position.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LoupePlacement {
    /// Lens offset inside the stage element (its layout origin is `(0, 0)`).
    lens: [f32; 2],
    /// Magnified photo offset inside the lens.
    pixels: [f32; 2],
    /// Whether the cursor is over (or near) the photo.
    visible: bool,
}

impl LoupeGeom {
    fn new(
        state: &DesktopState,
        item: &ItemSummary,
        stage: (f32, f32),
        origin: (f32, f32),
    ) -> Option<Self> {
        let ratio = stage_ratio(state, item);
        let zoom = clamp_zoom(state.viewer_zoom);
        let pan = clamp_pan(state.viewer_pan, zoom, stage);
        let fitted_w = fit_extent(ratio, stage);
        let fitted_h = if ratio > 0.0 { fitted_w / ratio } else { 0.0 };
        if fitted_w <= 1.0 || fitted_h <= 1.0 {
            return None;
        }
        let img_w = fitted_w * zoom;
        let img_h = fitted_h * zoom;
        let img_x = (stage.0 - img_w) * 0.5 + pan.0;
        let img_y = (stage.1 - img_h) * 0.5 + pan.1;
        Some(Self {
            stage,
            origin,
            img: (img_x, img_y, img_w, img_h),
            lens: if state.prefs.viewer_loupe_square {
                LOUPE_LENS_SQUARE
            } else {
                LOUPE_LENS_CIRCLE
            },
            mag: state.prefs.viewer_loupe_zoom.clamp(1.5, 8.0),
        })
    }

    /// Re-bases the geometry on the stage element's real laid-out size `(w, h)` (padding
    /// included). The view sizes the photo from its estimated stage and the element centres it,
    /// so any difference shifts the photo by half of it.
    fn fitted_to(self, w: f32, h: f32) -> Self {
        let actual = (
            (w - 2.0 * self.origin.0).max(1.0),
            (h - 2.0 * self.origin.1).max(1.0),
        );
        if w <= 0.0 || h <= 0.0 {
            return self;
        }
        let dx = (actual.0 - self.stage.0) * 0.5;
        let dy = (actual.1 - self.stage.1) * 0.5;
        Self {
            stage: actual,
            img: (self.img.0 + dx, self.img.1 + dy, self.img.2, self.img.3),
            ..self
        }
    }

    /// Size of the magnified photo layer.
    fn magnified(&self) -> (f32, f32) {
        (self.img.2 * self.mag, self.img.3 * self.mag)
    }

    /// Places the lens centred on `norm` (clamped inside the stage) and pans the magnified
    /// photo so the pixel under the cursor sits under the reticle.
    fn place(&self, norm: (f32, f32)) -> LoupePlacement {
        let px = norm.0.clamp(0.0, 1.0) * self.stage.0;
        let py = norm.1.clamp(0.0, 1.0) * self.stage.1;
        let (ix, iy, iw, ih) = self.img;
        let visible = px >= ix - LOUPE_SLACK
            && px <= ix + iw + LOUPE_SLACK
            && py >= iy - LOUPE_SLACK
            && py <= iy + ih + LOUPE_SLACK;
        let u = ((px - ix) / iw.max(1e-3)).clamp(0.0, 1.0);
        let v = ((py - iy) / ih.max(1e-3)).clamp(0.0, 1.0);
        let (mag_w, mag_h) = self.magnified();
        let half = self.lens * 0.5;
        let max_left = (self.stage.0 - self.lens - LOUPE_EDGE_GAP).max(LOUPE_EDGE_GAP);
        let max_top = (self.stage.1 - self.lens - LOUPE_EDGE_GAP).max(LOUPE_EDGE_GAP);
        let left = (px - half).clamp(LOUPE_EDGE_GAP, max_left);
        let top = (py - half).clamp(LOUPE_EDGE_GAP, max_top);
        LoupePlacement {
            lens: [self.origin.0 + left, self.origin.1 + top],
            pixels: [half - u * mag_w, half - v * mag_h],
            visible,
        }
    }
}

/// Per-surface live loupe handles. Pointer moves write these and call [`Tx::live_only`], so the
/// lens follows the cursor on the GPU with no view rebuild.
struct LoupeLive {
    lens: rune::Live<[f32; 2]>,
    pixels: rune::Live<[f32; 2]>,
    opacity: rune::Live<f32>,
    /// Last normalized cursor position over this surface's stage, tracked even with the loupe
    /// off so `Z` can open the lens right under the pointer.
    cursor: Cell<Option<(f32, f32)>>,
    /// The pointer left the stage while the loupe was on.
    left_stage: Cell<bool>,
    /// The stage element's real laid-out size, from layout reports and pointer events.
    measured: Cell<Option<(f32, f32)>>,
}

impl LoupeLive {
    fn new() -> Self {
        Self {
            lens: rune::Live::new([0.0, 0.0]),
            pixels: rune::Live::new([0.0, 0.0]),
            opacity: rune::Live::new(1.0),
            cursor: Cell::new(None),
            left_stage: Cell::new(false),
            measured: Cell::new(None),
        }
    }

    /// Cursor to place the lens at: the last one seen, else the stage centre.
    fn cursor_or_center(&self) -> (f32, f32) {
        self.cursor.get().unwrap_or((0.5, 0.5))
    }

    /// `geom` re-based on the measured stage size, when one is known.
    fn measured_geom(&self, geom: LoupeGeom) -> LoupeGeom {
        match self.measured.get() {
            Some((w, h)) => geom.fitted_to(w, h),
            None => geom,
        }
    }

    fn apply(&self, placement: LoupePlacement) {
        self.lens.set(placement.lens);
        self.pixels.set(placement.pixels);
        let shown = placement.visible && !self.left_stage.get();
        self.opacity.set(if shown { 1.0 } else { 0.0 });
    }
}

thread_local! {
    static LOUPE_LIVES: [LoupeLive; 3] = [LoupeLive::new(), LoupeLive::new(), LoupeLive::new()];
}

fn with_loupe<R>(surface: ViewerSurface, f: impl FnOnce(&LoupeLive) -> R) -> R {
    LOUPE_LIVES.with(|lives| f(&lives[surface.index()]))
}

/// Last normalized cursor the `surface` stage saw, if any.
#[cfg(test)]
pub(crate) fn loupe_cursor(surface: ViewerSurface) -> Option<(f32, f32)> {
    with_loupe(surface, |l| l.cursor.get())
}

/// Current live lens offset, pixel offset and opacity for `surface` (tests and tooling).
#[cfg(test)]
pub(crate) fn loupe_live_values(surface: ViewerSurface) -> ([f32; 2], [f32; 2], f32) {
    with_loupe(surface, |l| (l.lens.get(), l.pixels.get(), l.opacity.get()))
}

/// Whether the loupe can magnify the active item (stills and animated images, not video).
fn loupe_applies(state: &DesktopState) -> bool {
    image_tools_apply(active_summary(state))
}

/// Runs the image click that waited out the double-click window (toggles the chrome). A click
/// still waiting when the viewer closed is dropped, never applied to the next viewer.
pub fn tick_chrome_tap(state: &mut DesktopState) -> bool {
    if !state.any_viewer_open() {
        state.viewer_tap = crate::tap_debounce::TapDebounce::default();
        return false;
    }
    if state.viewer_tap.take_due(crate::tap_debounce::mono_s()) {
        toggle_viewer_overlay(state);
        return true;
    }
    false
}

/// Toggles the loupe from `Z` (every viewer surface) and the toolbar buttons. Turning it on
/// over a video explains why nothing appears instead of silently doing nothing; turning it off
/// always works.
pub fn toggle_loupe(state: &mut DesktopState) -> bool {
    state.status_toast_filter = None;
    if !state.viewer_loupe_active && !loupe_applies(state) {
        state.status_toast =
            Some("Loupe works on photos — not available for this item".to_string());
        return true;
    }
    state.viewer_loupe_active = !state.viewer_loupe_active;
    // The lens already shows its magnification. Avoid mounting a toast on every toggle.
    true
}

/// Records the pointer over a stage and, when the loupe is on, moves the lens and its pixels
/// through live values only: no state the view reads changes, so nothing rebuilds.
fn loupe_pointer_move(
    surface: ViewerSurface,
    geom: Option<LoupeGeom>,
    origin: (f32, f32),
    ev: &PointerEvent,
    tx: &mut Tx,
) {
    tx.live_only();
    with_loupe(surface, |l| {
        if ev.w > 0.0 && ev.h > 0.0 {
            l.measured.set(Some((ev.w, ev.h)));
        }
        let w = (ev.w - 2.0 * origin.0).max(1.0);
        let h = (ev.h - 2.0 * origin.1).max(1.0);
        let norm = (
            ((ev.x - origin.0) / w).clamp(0.0, 1.0),
            ((ev.y - origin.1) / h).clamp(0.0, 1.0),
        );
        l.cursor.set(Some(norm));
        l.left_stage.set(false);
        if let Some(g) = geom {
            l.apply(l.measured_geom(g).place(norm));
        }
    });
}

/// Records the stage's real size and re-places the lens, live only.
fn loupe_stage_layout(
    surface: ViewerSurface,
    geom: Option<LoupeGeom>,
    rect: [f32; 4],
    tx: &mut Tx,
) {
    tx.live_only();
    with_loupe(surface, |l| {
        l.measured.set(Some((rect[2], rect[3])));
        if let Some(g) = geom {
            l.apply(l.measured_geom(g).place(l.cursor_or_center()));
        }
    });
}

/// Hides the lens while the pointer is off the stage and shows it again on re-entry (even with
/// no move, as when an overlay closes under a still cursor), live only.
fn loupe_hover_change(surface: ViewerSurface, geom: Option<LoupeGeom>, inside: bool, tx: &mut Tx) {
    tx.live_only();
    with_loupe(surface, |l| {
        l.left_stage.set(!inside);
        match geom {
            Some(g) if inside => l.apply(l.measured_geom(g).place(l.cursor_or_center())),
            _ if !inside => {
                l.opacity.set(0.0);
            }
            _ => {}
        }
    });
}

/// Returns the active displayable pixel buffer for `item`, using the live animated frame when
/// an animation is decoded so the optical loupe matches the animated stage frame-for-frame.
fn active_loupe_pixels(state: &DesktopState, item: &ItemSummary) -> Option<rune::Pixels> {
    if is_animated_image_item(item) {
        let anim_frame = ANIM_SESSION.with(|slot| {
            let guard = slot.borrow();
            guard
                .as_ref()
                .filter(|s| s.item_id == item.id)
                .and_then(|s| match &s.load {
                    AnimLoadState::Ready { frames, .. } => {
                        frames.get(s.frame_idx).map(|(p, _)| p.clone())
                    }
                    _ => None,
                })
        });
        if anim_frame.is_some() {
            return anim_frame;
        }
    }
    stage_pixels(state, item)
}

/// Cursor-following optical loupe lens (`220×220` circle or `240×240` precision squircle)
/// magnifying the full-resolution image under the pointer with zero CPU cropping.
///
/// The lens and its magnified layer are laid out at a fixed origin and moved with
/// [`El::live_offset`], so pointer moves never rebuild the view. Builds with the loupe off
/// reset the hover-out flag, so `Z` always opens the lens at the last cursor (or the centre).
fn loupe_lens_overlay(
    state: &DesktopState,
    surface: ViewerSurface,
    geom: Option<LoupeGeom>,
) -> Option<El> {
    if !state.viewer_loupe_active {
        with_loupe(surface, |l| l.left_stage.set(false));
        return None;
    }
    let geom = geom?;
    let item = active_summary(state)?;
    let pixels = active_loupe_pixels(state, item).map(|p| edit::display_pixels(state, &p));
    let (live_lens, live_pixels, live_opacity) = with_loupe(surface, |l| {
        l.apply(l.measured_geom(geom).place(l.cursor_or_center()));
        (l.lens.clone(), l.pixels.clone(), l.opacity.clone())
    });

    let square = state.prefs.viewer_loupe_square;
    let lens_size = geom.lens;
    let radius = if square { 32.0 } else { lens_size * 0.5 };
    let mag = geom.mag;
    let (mag_w, mag_h) = geom.magnified();
    let filter = if mag >= 4.0 {
        ImageFilter::Nearest
    } else {
        ImageFilter::Linear
    };
    let mag_label = if (mag - mag.round()).abs() < 0.05 {
        format!("{:.0}×", mag.round())
    } else {
        format!("{mag:.1}×")
    };

    let c = lens_size * 0.5;
    let crosshair = el()
        .key("viewer-loupe-reticle")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .shape_with(move |_, _| {
            let mut shape = Shape::new();
            for (p0, p1) in [
                ([c - 9.0, c], [c - 3.5, c]),
                ([c + 3.5, c], [c + 9.0, c]),
                ([c, c - 9.0], [c, c - 3.5]),
                ([c, c + 3.5], [c, c + 9.0]),
            ] {
                shape = shape
                    .line(p0, p1, 2.2, LineCap::Round, rgba(0, 0, 0, 0.55))
                    .line(p0, p1, 1.1, LineCap::Round, rgba(255, 255, 255, 0.80));
            }
            shape
        });

    let mut lens = el()
        .key("viewer-loupe-lens")
        .instant_changes()
        .instant_entrances()
        .absolute(0.0, 0.0)
        .size(lens_size, lens_size)
        .live_offset(&live_lens)
        .live_opacity(&live_opacity)
        .radius(radius)
        .continuous_corners()
        .clip_rounded(radius)
        .fill(rgba(8, 9, 13, 1.0))
        // A crisp two-tone ring and one tight shadow: cheap to composite every frame.
        .border(1.5, rgba(255, 255, 255, 0.82))
        .outline(1.0, 0.0, rgba(0, 0, 0, 0.72))
        .shadow(2.0, 8.0, rgba(0, 0, 0, 0.45));
    if let Some(pixels) = pixels {
        lens = lens.child(
            el().key("viewer-loupe-pixels")
                .absolute(0.0, 0.0)
                .size(mag_w, mag_h)
                .live_offset(&live_pixels)
                .pixels_fit(&pixels, SurfaceFit::Fill)
                .image_filter(filter),
        );
    }
    Some(
        lens.child(crosshair).child(
            row()
                .key("viewer-loupe-badge")
                .pin(Some(0.0), None, Some(0.0), Some(10.0))
                .justify_center()
                .child(
                    row()
                        .h(20.0)
                        .px(8.0)
                        .center()
                        .radius(10.0)
                        .continuous_corners()
                        .fill(rgba(10, 12, 18, 0.86))
                        .border(1.0, rgba(255, 255, 255, 0.18))
                        .child(
                            text(mag_label)
                                .font(TYPE_MICRO_TABULAR)
                                .color(rgba(245, 247, 252, 1.0)),
                        ),
                ),
        ),
    )
}

/// Top-bar Loupe toggle button (`Z` shortcut / button; expands to show `2.5×` while active).
fn loupe_toggle_button(state: &DesktopState, theme: &PhoenixTheme, colors: &ViewerColors) -> El {
    let active = state.viewer_loupe_active;
    let mag = state.prefs.viewer_loupe_zoom;
    let mut btn = row()
        .key("viewer-loupe-toggle")
        .h(ACTION_BUTTON)
        .px(if active { 8.0 } else { 5.5 })
        .gap(5.0)
        .center()
        .radius(ACTION_RADIUS)
        .continuous_corners()
        .role("button")
        .label(if active {
            "Disable Loupe magnifier (Z)"
        } else {
            "Enable Loupe magnifier (Z)"
        })
        .help("Loupe detail magnifier (Z · Scroll adjusts zoom · Shift+Z toggles circle/square)")
        .focusable(true)
        .checked(active)
        .press_scale(0.96)
        .fill(if active {
            theme.accent.alpha(0.18)
        } else {
            ACTION_FILL
        })
        .hover_fill(if active {
            theme.accent.alpha(0.18)
        } else {
            colors.hover
        })
        .border(
            1.0,
            if active {
                theme.accent.alpha(0.42)
            } else {
                ACTION_BORDER
            },
        )
        .on_press(|state: &mut DesktopState, tx: &mut Tx| {
            tx.instant();
            toggle_loupe(state);
        })
        .child(
            icon(&assets::LOUPE_MAGNIFIER, ACTION_ICON).color(if active {
                theme.selection
            } else {
                theme.glass_text_secondary
            }),
        );
    if active {
        btn = btn.child(
            text(format!("{mag:.1}×"))
                .font(TYPE_MICRO_TABULAR)
                .color(rgba(245, 247, 252, 1.0)),
        );
    }
    btn
}

/// The viewing tools: transform, slideshow, favourite, file actions, inspector and fullscreen.
#[allow(clippy::too_many_arguments)]
fn view_actions(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    active: Option<&ItemSummary>,
    fullscreen: bool,
    detached: bool,
    compact: bool,
) -> El {
    let id = active.map(|item| item.id);
    let favourite = active.is_some_and(|item| item.favourite);

    let image_tools = image_tools_apply(active);
    // A demo fixture's pre-posed crop ignores edits, so its edit tools would do nothing.
    let edit_tools = image_tools && !active.is_some_and(|item| uses_framed_variant(state, item));
    row()
        .key("viewer-actions")
        .gap(4.0)
        .center_y()
        .children(edit_tools.then(|| edit::tool_buttons(state, theme, colors, active, compact)))
        .children(edit_tools.then(|| el().w(1.0).h(16.0).mx(3.0).fill(colors.hair)))
        .child(
            row()
                .key("viewer-slideshow-group")
                .gap(1.0)
                .center_y()
                .child(action_button(
                    "viewer-slideshow",
                    if state.viewer_slideshow {
                        "Pause slideshow (S)"
                    } else {
                        "Start slideshow (S)"
                    },
                    &assets::SLIDESHOW,
                    state.viewer_slideshow,
                    theme,
                    colors,
                    |state: &mut DesktopState, _tx: &mut Tx| {
                        state.viewer_slideshow = !state.viewer_slideshow;
                        if state.viewer_slideshow && state.viewer_slideshow_auto_hide {
                            state.viewer_chrome_hidden = true;
                        }
                        state.status_toast = Some(if state.viewer_slideshow {
                            format!(
                                "Slideshow started ({:.0}s{})",
                                state.viewer_slideshow_interval_s,
                                if state.viewer_slideshow_shuffle {
                                    " · Shuffle"
                                } else {
                                    ""
                                }
                            )
                        } else {
                            "Slideshow paused".to_string()
                        });
                    },
                ))
                .child(
                    el().key("viewer-slideshow-options")
                        .size(18.0, ACTION_BUTTON)
                        .radius(ACTION_RADIUS)
                        .center()
                        .role("button")
                        .label("Slideshow options")
                        .help("Slideshow options")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(if state.viewer_slideshow_menu_open {
                            theme.accent.alpha(0.18)
                        } else {
                            ACTION_FILL
                        })
                        .hover_fill(colors.hover)
                        .border(
                            1.0,
                            if state.viewer_slideshow_menu_open {
                                theme.accent.alpha(0.42)
                            } else {
                                ACTION_BORDER
                            },
                        )
                        .child(icon(&assets::CARET_DOWN, 11.0).color(
                            if state.viewer_slideshow_menu_open {
                                theme.accent
                            } else {
                                theme.glass_text_secondary
                            },
                        ))
                        .on_press(|state: &mut DesktopState| {
                            state.viewer_slideshow_menu_open = !state.viewer_slideshow_menu_open;
                        }),
                ),
        )
        .child(action_button(
            "viewer-compare",
            if state.viewer_compare_item.is_some() {
                state.tr("viewer.exit_compare")
            } else {
                state.tr("viewer.compare")
            },
            &assets::COMPARE,
            state.viewer_compare_item.is_some(),
            theme,
            colors,
            |state: &mut DesktopState, _tx: &mut Tx| toggle_compare(state),
        ))
        .child(action_button(
            "viewer-fav",
            if favourite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            },
            if favourite {
                &assets::HEART_FILLED
            } else {
                &assets::HEART_OUTLINE
            },
            favourite,
            theme,
            colors,
            move |state: &mut DesktopState, _tx: &mut Tx| {
                if let Some(id) = id {
                    state.apply_item_favourite(id, !favourite);
                }
            },
        ))
        .child(command_button(
            "viewer-reveal",
            REVEAL_LABEL,
            &assets::FOLDER_OPEN,
            theme,
            colors,
            move |state: &mut DesktopState, tx: &mut Tx| {
                if let Some(id) = id {
                    reveal_item(state, tx, id);
                }
            },
        ))
        .child(command_button(
            "viewer-open-external",
            if active_is_bookmark(state) {
                "Open in Browser"
            } else if active.is_some_and(|it| it.kind == MediaKind::Video) {
                "Open in Default Player"
            } else {
                "Open in the default app"
            },
            &assets::EXTERNAL_LINK,
            theme,
            colors,
            move |state: &mut DesktopState, tx: &mut Tx| {
                if let Some(id) = id {
                    open_item_external(state, tx, id);
                }
            },
        ))
        .children(
            (active.is_some_and(|it| it.kind == MediaKind::Video)
                && crate::funscript::enabled(state))
            .then(|| {
                action_button(
                    "viewer-top-funscript",
                    "Funscript: script, sync and devices",
                    &assets::BOLT,
                    crate::funscript::ui::dock_active(),
                    theme,
                    colors,
                    |state: &mut DesktopState, tx: &mut Tx| {
                        player_ui::run(state, tx, player_ui::Act::ToggleFunscript);
                    },
                )
            }),
        )
        .child(action_button(
            "viewer-chrome-toggle",
            "Hide overlay (Tab)",
            &assets::EYE_OFF,
            state.viewer_chrome_hidden,
            theme,
            colors,
            |state: &mut DesktopState, _tx: &mut Tx| {
                toggle_viewer_overlay(state);
            },
        ))
        .child(action_button(
            "viewer-inspector-toggle",
            if state.viewer_inspector_open {
                "Hide inspector"
            } else {
                "Show inspector"
            },
            &assets::SIDEBAR_RIGHT,
            state.viewer_inspector_open,
            theme,
            colors,
            |state: &mut DesktopState, _tx: &mut Tx| {
                state.viewer_inspector_open = !state.viewer_inspector_open;
            },
        ))
        .child(action_button(
            if detached {
                "viewer-redock"
            } else {
                "viewer-detach"
            },
            if detached {
                "Re-dock viewer into main window"
            } else {
                "Detach viewer to separate window (Shift+V)"
            },
            if detached {
                &assets::SIDEBAR_RIGHT
            } else {
                &assets::WIN_RESTORE
            },
            detached,
            theme,
            colors,
            move |state: &mut DesktopState, tx: &mut Tx| {
                if detached {
                    state.viewer_detached = false;
                    state.detached_viewer_handle = None;
                    state.viewer_pane_open = true;
                    clear_detached_viewer_edit(state);
                    tx.close_window();
                } else {
                    open_detached_viewer(state, tx);
                }
            },
        ))
        .child(action_button(
            "viewer-fullscreen",
            if fullscreen {
                state.tr("viewer.exit_fullscreen")
            } else {
                state.tr("viewer.fullscreen")
            },
            if fullscreen {
                &assets::FULLSCREEN_EXIT
            } else {
                &assets::FULLSCREEN_ENTER
            },
            fullscreen,
            theme,
            colors,
            move |state: &mut DesktopState, tx: &mut Tx| {
                // Flip what the button showed, so a window the OS already un-fullscreened still
                // goes the way the press reads.
                let next = !fullscreen;
                if detached {
                    state.detached_viewer_fullscreen = next;
                    crate::window_pin::set_detached_full_screen(tx, next);
                } else {
                    state.viewer_fullscreen = next;
                    crate::window_pin::set_full_screen(tx, next);
                }
                // Top-bar fullscreen keeps chrome visible (so the Exit Fullscreen glyph stays
                // reachable); immersive chrome-hidden fullscreen is entered via F / double-click /
                // the in-stage video fullscreen button.
                state.last_viewer_pointer_move_s = state.viewer_clock_s;
            },
        ))
}

/// Toggles the side-by-side comparator: off when already comparing, otherwise on against the
/// next item in the window (or the previous one at the end of the window).
fn toggle_compare(state: &mut DesktopState) {
    if state.viewer_compare_item.is_some() {
        state.viewer_compare_item = None;
        return;
    }
    let Some(active) = state.selected_item else {
        return;
    };
    let Some(index) = state.store.index_of(active) else {
        return;
    };
    let neighbour = state
        .store
        .id_at(index + 1)
        .or_else(|| {
            index
                .checked_sub(1)
                .and_then(|prev| state.store.id_at(prev))
        })
        .filter(|id| *id != active);
    state.viewer_compare_item = neighbour;
}

/// `5 / 12 · 2160 × 3840 · JPG` for the top bar's meta text, preferring full detail dimensions
/// when the loaded detail matches the active item so viewer, inspector and status bar agree.
fn item_meta(
    state: &DesktopState,
    item: &ItemSummary,
    index: Option<usize>,
    total: usize,
) -> String {
    let (width, height) = state
        .selected_item_detail
        .as_ref()
        .filter(|detail| detail.id == item.id)
        .map_or((item.width, item.height), |detail| {
            (detail.width, detail.height)
        });
    let position = match index {
        Some(index) if total > 0 => format!("{} / {total} · ", index + 1),
        _ => String::new(),
    };
    // An edited picture (turned, cropped) is shown at its edited size; saying so keeps the
    // number from being mistaken for the file's.
    let edit = state.item_edit(item.id);
    let (width, height, edited) = if !edit.is_identity() && width > 0 && height > 0 {
        let (w, h) = edit.output_size(width, height);
        (w, h, " (edited)")
    } else {
        (width, height, "")
    };
    format!(
        "{position}{width} × {height}{edited} · {}",
        item.ext.to_uppercase()
    )
}

/// Crisp desktop zoom group: `-`, the percentage readout, `+`, a hairline divider, then the
/// `100%` and `Fit` shortcuts.
fn zoom_group(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    stage: (f32, f32),
    active: Option<&ItemSummary>,
    scale: f32,
) -> El {
    let zoom = clamp_zoom(state.viewer_zoom);
    let stage = stage_cell(state, stage);
    let actual = zoom_actual(state, active, stage, scale);
    row()
        .key("viewer-zoom-group")
        .h(28.0)
        .px(3.0)
        .gap(2.0)
        .center_y()
        .radius(14.0)
        .continuous_corners()
        .fill(rgba(255, 255, 255, 0.07))
        .border(1.0, rgba(255, 255, 255, 0.08))
        .child(zoom_step_button(
            "viewer-zoom-out",
            "Zoom out",
            &assets::MINUS,
            theme,
            colors,
            move |state: &mut DesktopState| set_zoom(state, zoom_out(state.viewer_zoom), stage),
        ))
        .child(
            // A box of fixed width with the number centred in tabular figures: the toolbar to
            // its right never shifts when the readout goes from `42%` to `1,000%`.
            el().key("viewer-zoom-level")
                .w(ZOOM_READOUT_W)
                .h(26.0)
                .center()
                .radius(4.0)
                .role("button")
                .label("Zoom presets")
                .help("Zoom presets")
                .focusable(true)
                .hover_fill(colors.hover)
                .on_press(|state: &mut DesktopState| {
                    state.viewer_edit.menu = if state.viewer_edit.menu == Some(edit::EditMenu::Zoom)
                    {
                        None
                    } else {
                        Some(edit::EditMenu::Zoom)
                    };
                })
                .child(
                    text(format!("{}%", zoom_readout_percent(zoom, actual)))
                        .key("viewer-zoom-level-text")
                        .font(TYPE_MICRO_CONTROL.features("'tnum' 1"))
                        .color(theme.glass_text_secondary),
                ),
        )
        .child(zoom_step_button(
            "viewer-zoom-in",
            "Zoom in",
            &assets::PLUS,
            theme,
            colors,
            move |state: &mut DesktopState| set_zoom(state, zoom_in(state.viewer_zoom), stage),
        ))
        .child(el().w(1.0).h(12.0).mx(2.0).fill(colors.hair))
        .child(zoom_text_button(
            "viewer-zoom-actual",
            "Actual size (1 image pixel = 1 screen pixel)",
            "1:1",
            (zoom - actual).abs() < ZOOM_MATCH_EPS,
            theme,
            colors,
            move |state: &mut DesktopState| set_zoom(state, actual, stage),
        ))
        .child(zoom_text_button(
            "viewer-zoom-fit",
            "Fit to window",
            "Fit",
            (zoom - zoom_fit()).abs() < ZOOM_MATCH_EPS,
            theme,
            colors,
            move |state: &mut DesktopState| set_zoom(state, zoom_fit(), stage),
        ))
}

/// Width of the zoom percentage's box: room for `1,000%`.
const ZOOM_READOUT_W: f32 = 52.0;

/// Tolerance for "the zoom is at Fit / 1:1" highlighting.
const ZOOM_MATCH_EPS: f32 = 0.005;

/// The zoom readout as the share of the image's own pixels on screen: `zoom` is relative to
/// Fit, `actual` is the zoom at which one image pixel is one screen pixel, so a fitted
/// 4000 px photo on a 1680 px stage reads `42%`, and `1:1` always reads `100%`.
pub fn zoom_readout_percent(zoom: f32, actual: f32) -> u32 {
    if !actual.is_finite() || actual <= 0.0 || !zoom.is_finite() {
        return 100;
    }
    (zoom / actual * 100.0).round().max(1.0) as u32
}

/// Whether the transform / loupe / zoom tools apply to the active item (stills and animated
/// images; never videos or file cards).
pub fn image_tools_apply(active: Option<&ItemSummary>) -> bool {
    active.is_none_or(|item| matches!(item.kind, MediaKind::Image | MediaKind::AnimatedImage))
}

/// A `26 × 26` square control for the zoom group; labelled and keyboard reachable.
fn zoom_step_button(
    key: &'static str,
    label: &'static str,
    glyph: &'static Icon,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    el().key(key)
        .size(26.0, 26.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .press_scale(0.96)
        .hover_fill(colors.hover)
        .child(icon(glyph, 15.0).color(theme.glass_text_primary))
        .on_press(on_press)
}

/// A compact text shortcut (`100%`, `Fit`) inside the zoom group.
fn zoom_text_button(
    key: &'static str,
    label: &'static str,
    caption: &'static str,
    active: bool,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    el().key(key)
        .h(22.0)
        .px(8.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .checked(active)
        .press_scale(0.96)
        .fill(if active {
            theme.accent.alpha(0.18)
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if active {
            theme.accent.alpha(0.18)
        } else {
            colors.hover
        })
        .child(text(caption).font(TYPE_MICRO_CONTROL).color(if active {
            rgba(245, 247, 252, 1.0)
        } else {
            theme.glass_text_secondary
        }))
        .on_press(on_press)
}

/// The top bar's back control: a crisp 28 pt Back arrow returning to the library grid.
/// An inspector action can come from either window. Settings and plugin panels
/// belong to the library window, which the full-window viewer replaces entirely.
pub(crate) fn leave_for_panel(state: &mut DesktopState, tx: &mut Tx) {
    let detached = tx.window_key() == Some(crate::popup::DETACHED);
    if !state.viewer_open && !detached {
        return;
    }
    if detached {
        close_detached_viewer(state);
        crate::window_pin::focus_library();
    } else {
        crate::window_pin::set_full_screen(tx, false);
    }
    state.close_viewer();
    state.viewer_fullscreen = false;
    state.viewer_chrome_hidden = false;
    state.viewer_video_hovering = false;
    state.viewer_slideshow = false;
    state.viewer_slideshow_menu_open = false;
    state.viewer_compare_item = None;
    state.viewer_edit.menu = None;
    state.viewer_edit.eyedropper = false;
    state.viewer_inspector_open = false;
    reset_item_view(state);
    player_ui::picture_double_pressed();
    stop_video_player();
    crate::funscript::stop_all_devices();
    tx.instant();
}

/// Closing the viewer also stops active video playback and releases a native fullscreen window.
fn close_button(
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    fullscreen: bool,
    detached: bool,
) -> El {
    el().key("viewer-close")
        .size(ACTION_BUTTON, ACTION_BUTTON)
        .radius(ACTION_RADIUS)
        .continuous_corners()
        .center()
        .role("button")
        .label(if detached {
            "Close detached viewer"
        } else {
            "Back to library"
        })
        .help(if detached {
            "Close detached viewer"
        } else {
            "Back to library"
        })
        .help_keys(["Esc"])
        .focusable(true)
        .press_scale(0.96)
        .fill(ACTION_FILL)
        .hover_fill(colors.hover)
        .border(1.0, ACTION_BORDER)
        .child(icon(&assets::ARROW_LEFT, ACTION_ICON).color(theme.glass_text_primary))
        .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
            if !detached || !state.viewer_open {
                state.viewer_chrome_hidden = false;
                state.viewer_slideshow = false;
                state.viewer_slideshow_menu_open = false;
            }
            if detached {
                state.detached_viewer_fullscreen = false;
                state.viewer_detached = false;
                state.detached_viewer_handle = None;
                clear_detached_viewer_edit(state);
                if !state.any_viewer_open() {
                    stop_video_player();
                    edit::clear_grayscale_cache();
                    clear_font_preview_cache();
                    state.reset_viewer_model3d_state();
                }
                tx.close_window();
            } else {
                state.viewer_fullscreen = false;
                state.close_viewer();
                if !state.any_viewer_open() {
                    stop_video_player();
                    edit::clear_grayscale_cache();
                    clear_font_preview_cache();
                    state.reset_viewer_model3d_state();
                }
                if fullscreen {
                    crate::window_pin::set_full_screen(tx, false);
                }
            }
        })
}

/// A 28 pt square top-bar toggle with a 17 pt glyph; engaged actions read as a tinted control.
fn action_button(
    key: &'static str,
    label: impl Into<String>,
    glyph: &'static Icon,
    active: bool,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    action_control(
        key,
        label,
        glyph,
        active,
        Some(active),
        theme,
        colors,
        on_press,
    )
}

/// A one-shot action (reveal, open external): the same chrome as a toggle, but assistive tech
/// must not announce it as a checkable control.
fn command_button(
    key: &'static str,
    label: impl Into<String>,
    glyph: &'static Icon,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    action_control(key, label, glyph, false, None, theme, colors, on_press)
}

#[allow(clippy::too_many_arguments)]
fn action_control(
    key: &'static str,
    label: impl Into<String>,
    glyph: &'static Icon,
    active: bool,
    checked: Option<bool>,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    let label: String = label.into();
    let mut button = el()
        .key(key)
        .size(ACTION_BUTTON, ACTION_BUTTON)
        .radius(ACTION_RADIUS)
        .continuous_corners()
        .center()
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .press_scale(0.96)
        .fill(if active {
            theme.accent.alpha(0.18)
        } else {
            ACTION_FILL
        })
        .hover_fill(colors.hover)
        .border(
            1.0,
            if active {
                theme.accent.alpha(0.42)
            } else {
                ACTION_BORDER
            },
        )
        .focus_ring(2.0, 1.0, theme.selection)
        .child(icon(glyph, ACTION_ICON).color(if active {
            theme.selection
        } else {
            theme.glass_text_primary
        }))
        .on_press(on_press);
    if let Some(on) = checked {
        button = button.checked(on);
    }
    button
}

/// Keep both arrows in place and dim the one at the end of the list.
fn step_button(
    key: &'static str,
    label: &'static str,
    glyph: &'static Icon,
    theme: &PhoenixTheme,
    disabled: bool,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let button = el()
        .key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .disabled(disabled)
        .transition_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .size(STEP_SIZE, STEP_SIZE)
        .radius(STEP_SIZE * 0.5)
        .center()
        .fill(rgba(20, 22, 29, 0.72))
        .backdrop_blur(22.0)
        .border_gradient(1.0, rgba(255, 255, 255, 0.18), rgba(255, 255, 255, 0.05))
        .shadow(6.0, 20.0, rgba(0, 0, 0, 0.45))
        .opacity(if disabled { 0.25 } else { 1.0 })
        .child(icon(glyph, STEP_ICON).color(theme.glass_text_primary));
    if disabled {
        // Consume the click so it cannot toggle the controls on the stage below.
        button.on_press(|_: &mut DesktopState| {})
    } else {
        button
            .press_scale(0.96)
            .hover_fill(rgba(255, 255, 255, 0.18))
            .on_press(on_press)
    }
}

// ---------------------------------------------------------------------------
// File actions
// ---------------------------------------------------------------------------

/// Platform label for the reveal action, so the button names the real file manager.
#[cfg(target_os = "windows")]
pub(crate) const REVEAL_LABEL: &str = "Show in Explorer";
#[cfg(target_os = "macos")]
pub(crate) const REVEAL_LABEL: &str = "Show in Finder";
/// Rune reveals through the freedesktop `FileManager1` portal where it is available and only
/// falls back to opening the containing folder, so the label promises the folder, not a selection.
#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) const REVEAL_LABEL: &str = "Show in Folder";

/// Reveals the item's file in the platform file manager, selecting it where the platform can.
/// A path that is no longer on disk only reports a toast: the viewer never fails silently.
///
/// The path goes to `Tx::reveal_path`, which hands it to the OS off the UI thread (Finder,
/// Explorer's select verb, the freedesktop portal). Spawning a shell here would re-parse a file
/// name as a command line, so a library item called `a&calc.jpg` could run a second command.
pub(crate) fn reveal_item(state: &mut DesktopState, tx: &mut Tx, id: ItemId) {
    let Some(path) = state.file_action_path(id) else {
        state.status_toast = Some("No file on disk for this item".to_string());
        return;
    };
    // One stat before the handoff is a deliberate trade: it buys the "missing file" toast, where
    // a queued request for a file that is gone would fail silently after the frame.
    if !path.is_file() {
        state.status_toast = Some("File is missing from disk".to_string());
        return;
    }
    state.status_toast = Some(match tx.reveal_path(&path) {
        Ok(()) => format!("Revealing {}", file_name(&path)),
        Err(rune::OpenPathError::Unsupported) => "This platform cannot reveal files".to_string(),
        Err(_) => format!("Couldn't reveal {}", file_name(&path)),
    });
}

/// Opens the item's file in the OS default application, through the same OS handoff.
/// `.url` web bookmarks always route through the strict `http://`/`https://` browser opener.
pub(crate) fn open_item_external(state: &mut DesktopState, tx: &mut Tx, id: ItemId) {
    if state.is_locked() || state.reject_if_item_locked(id, "open this item") {
        return;
    }
    if crate::bookmark_preview::is_bookmark_item(state, id) {
        crate::bookmark_preview::open_bookmark_in_browser(state, tx, id);
        return;
    }
    let Some(path) = state.file_action_path(id) else {
        state.status_toast = Some("No file on disk for this item".to_string());
        return;
    };
    if crate::bookmark_preview::path_is_url_file(&path) {
        crate::bookmark_preview::open_bookmark_in_browser(state, tx, id);
        return;
    }
    if !path.is_file() {
        state.status_toast = Some("File is missing from disk".to_string());
        return;
    }
    state.status_toast = Some(match tx.open_path(&path) {
        Ok(()) => format!("Opening {}", file_name(&path)),
        Err(rune::OpenPathError::Unsupported) => "This platform cannot open files".to_string(),
        Err(_) => format!("Couldn't open {}", file_name(&path)),
    });
}

/// A native application picker can remain open as long as the user needs.
/// Keep both path resolution and the modal system call off the render thread.
pub(crate) fn choose_app(state: &mut DesktopState, id: ItemId) {
    if state.is_locked() || state.reject_if_item_locked(id, "open this item in another app") {
        return;
    }
    if crate::bookmark_preview::is_bookmark_item(state, id) {
        state.status_toast =
            Some("Web bookmarks open in your browser via Open in Browser".to_string());
        return;
    }
    let library = state.live_library.clone();
    let demo_path = state.item_media_paths.get(&id).map(|(p, _)| p.clone());
    let inbox = state.aux_inbox.clone();
    let wake = state.waker.clone();
    let worker = std::thread::Builder::new()
        .name("open-with".into())
        .spawn(move || {
            let path = match library {
                Some(lib) => lib.original_asset(id),
                None => demo_path,
            };
            if path
                .as_deref()
                .is_some_and(crate::bookmark_preview::path_is_url_file)
            {
                inbox.lock().unwrap_or_else(|e| e.into_inner()).push(
                    crate::state::AuxDelivery::OpenWithFailed(
                        "Web bookmarks open in your browser via Open in Browser".to_string(),
                    ),
                );
                if let Some(wake) = wake {
                    wake();
                }
                return;
            }
            let result = path
                .as_deref()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
                .and_then(phoenix_media::open_with::choose_app);
            if let Err(err) = result {
                let message = if err.kind() == std::io::ErrorKind::NotFound {
                    "Original file is missing".to_string()
                } else {
                    format!("Couldn't open the application chooser ({err})")
                };
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(crate::state::AuxDelivery::OpenWithFailed(message));
                if let Some(wake) = wake {
                    wake();
                }
            }
        });
    if let Err(err) = worker {
        state.status_toast = Some(format!("Couldn't start the application chooser ({err})"));
    }
}

/// Trash or restore the clicked item only. Capture neighbours before the edit
/// changes the query so the viewer stays in place, even at the end of a list.
pub(crate) fn remove_from_viewer(state: &mut DesktopState, id: ItemId, tx: &mut Tx) {
    if !state.store.contains(id) || state.reject_if_item_edit_blocked("change this item") {
        return;
    }
    let active = state.selected_item == Some(id);
    let next = state.store.index_of(id).and_then(|index| {
        state.store.id_at(index + 1).or_else(|| {
            index
                .checked_sub(1)
                .and_then(|prev| state.store.id_at(prev))
        })
    });
    let success = if state.trash_view {
        state.apply_items_restore(&[id])
    } else {
        state.apply_items_trash(&[id])
    };
    if !success {
        return;
    }
    if state.viewer_compare_item == Some(id) {
        state.viewer_compare_item = None;
    }
    if !active {
        return;
    }
    stop_video_player();
    crate::funscript::stop_all_devices();
    state.viewer_slideshow = false;
    state.viewer_slideshow_menu_open = false;
    state.viewer_tap = crate::tap_debounce::TapDebounce::default();
    state.end_crop_session();
    reset_item_view(state);
    if let Some(next) = next {
        if state.viewer_compare_item == Some(next) {
            state.viewer_compare_item = None;
        }
        state.select_single(next);
        if let Some(index) = state.store.index_of(next) {
            state.store.request_around(index, FILMSTRIP_NEIGHBOURS + 2);
        }
    } else {
        state.clear_selection();
        state.close_viewer();
        state.viewer_compare_item = None;
        state.viewer_chrome_hidden = false;
        state.viewer_pane_open = false;
        if state.viewer_fullscreen {
            state.viewer_fullscreen = false;
            crate::window_pin::set_full_screen(tx, false);
        }
        if state.viewer_detached {
            close_detached_viewer(state);
        }
    }
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Compact docked bottom filmstrip: the neighbouring window items, the active one ringed in the
/// selection accent.
fn filmstrip(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    index: Option<usize>,
) -> El {
    let total = state.store.len();
    let centre = index.unwrap_or(0);
    let start = centre.saturating_sub(FILMSTRIP_NEIGHBOURS).min(total);
    let end = (centre + FILMSTRIP_NEIGHBOURS + 1).min(total);
    let start = start.min(end);

    row()
        .key("viewer-filmstrip")
        .transition_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .on_press(|_: &mut DesktopState| {})
        .h(FILMSTRIP_HEIGHT)
        .px(12.0)
        .fill(rgba(17, 17, 18, 0.92))
        .border_sides([1.0, 0.0, 0.0, 0.0], colors.hair)
        .items_center()
        .justify_center()
        .child(
            row()
                .key("viewer-filmstrip-dock")
                .h(FILMSTRIP_HEIGHT - 10.0)
                .px(8.0)
                .gap(6.0)
                .items_center()
                .min_w(0.0)
                .shrink()
                .scroll_x()
                .children(
                    (start..end)
                        .filter_map(|position| state.store.get(position))
                        .map(|item| {
                            filmstrip_item(
                                item,
                                state,
                                state.selected_item == Some(item.id),
                                theme,
                                colors,
                            )
                        }),
                ),
        )
}

fn filmstrip_item(
    item: &ItemSummary,
    state: &DesktopState,
    active: bool,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
) -> El {
    let id = item.id;
    let photo = state.item_media_paths.get(&id).and_then(|(path, variant)| {
        if *variant == 0 {
            match edit::edited_tile(state, id, path) {
                Some(edited) => edited,
                None => assets::load_cover_cached(path)
                    .or_else(|| assets::load_tile_async(path, state.waker.clone())),
            }
        } else {
            assets::load_framed_pixels(path, *variant)
        }
    });
    let (strip_w, strip_h) = edit::view_dims(state, item);
    let mut thumb = el()
        .key(format!("filmstrip-{}", id.0))
        .size(
            filmstrip_tile_width(strip_w, strip_h),
            FILMSTRIP_THUMB_HEIGHT,
        )
        .radius(FILMSTRIP_RADIUS)
        .clip_rounded(FILMSTRIP_RADIUS)
        .fill(colors.cell)
        .role("button")
        .label(format!("Show {} in the viewer", item.name))
        .focusable(true)
        .hover_fill(colors.hover)
        .hover_group_pointer()
        .press_scale(0.97)
        .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
            state.select_single(id);
            tx.scroll_into_view(format!("filmstrip-{}", id.0));
        });
    thumb = match photo {
        Some(pixels) => thumb.pixels_fit(&pixels, SurfaceFit::Fill),
        None => thumb.linear_gradient(PI, palette_stops(item)),
    };
    // The ring is a child drawn over the picture: a border on the tile itself is painted under
    // a real image and the current tile would lose its selection ring.
    if active {
        thumb = thumb.child(
            row()
                .key("filmstrip-current")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(15.0)
                .center()
                .fill(rgba(0, 0, 0, 0.78))
                .child(
                    text(format!("{}", state.store.index_of(id).unwrap_or(0) + 1))
                        .font(ui::TYPE_MICRO_TABULAR)
                        .color(theme.glass_text_primary)
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    } else {
        // Fade the veil on the compositor. Hover never rebuilds a row of thumbnails.
        thumb = thumb.child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(rgba(0, 0, 0, 0.38))
                .group_opacity(1.0, 0.0)
                .opacity_motion(ui::FEEDBACK),
        );
    }
    crate::grid::viewer_item_menu(thumb, item).child(
        el().key(format!("filmstrip-ring-{}", id.0))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radius(FILMSTRIP_RADIUS)
            .border(
                if active { 2.0 } else { 1.0 },
                if active {
                    theme.selection
                } else {
                    rgba(255, 255, 255, 0.10)
                },
            ),
    )
}

/// Scrolls the main Viewer filmstrip to the selected tile once per selection change, whatever
/// changed it (keys, the stage buttons, the wheel, the slideshow, a double-click open).
pub fn reveal_filmstrip_selection(state: &mut DesktopState, tx: &mut Tx) {
    // The main poll runs this first with a `Tx`: keep playing video repainting at 30 Hz.
    if let Some(interval) = video_wake_interval(state) {
        tx.wake_after(interval);
    }
    if !state.viewer_open {
        state.filmstrip_revealed = None;
        return;
    }
    if state.selected_item != state.filmstrip_revealed
        && let Some(id) = state.selected_item
    {
        tx.scroll_into_view(format!("filmstrip-{}", id.0));
        state.filmstrip_revealed = Some(id);
    }
}

/// Scrolls the detached Viewer window's filmstrip to the selected tile once per selection change,
/// tracked independently from the main window's `filmstrip_revealed` so the two polls never race.
pub fn reveal_detached_filmstrip_selection(state: &mut DesktopState, tx: &mut Tx) {
    if !state.viewer_detached {
        state.detached_filmstrip_revealed = None;
        return;
    }
    if state.selected_item != state.detached_filmstrip_revealed
        && let Some(id) = state.selected_item
    {
        tx.scroll_into_view(format!("filmstrip-{}", id.0));
        state.detached_filmstrip_revealed = Some(id);
    }
}

/// A filmstrip tile's width: its item's aspect ratio (clamped to `0.6..=1.8` so panoramas
/// and slivers stay tappable) times the fixed tile height; unknown sizes are 2:3 portrait.
pub fn filmstrip_tile_width(width: u32, height: u32) -> f32 {
    let ratio = if width > 0 && height > 0 {
        width as f32 / height as f32
    } else {
        2.0 / 3.0
    };
    (FILMSTRIP_THUMB_HEIGHT * ratio.clamp(0.6, 1.8)).round()
}

/// Floating Liquid Glass Slideshow Options popover anchored directly below the slideshow caret.
fn slideshow_options_popover(
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
) -> El {
    let intervals: &[(f64, &str)] = &[
        (1.0, "1s"),
        (2.0, "2s"),
        (3.0, "3s"),
        (5.0, "5s"),
        (10.0, "10s"),
    ];
    let mut interval_row = row().gap(4.0).w_full();
    for &(secs, label) in intervals {
        let active = (state.viewer_slideshow_interval_s - secs).abs() < 0.05;
        interval_row = interval_row.child(
            el().key(format!("slideshow-int-{}", secs as u32))
                .grow(1.0)
                .h(26.0)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .center()
                .role("button")
                .label(format!("Slide interval {label}"))
                .focusable(true)
                .press_scale(0.96)
                .fill(if active {
                    theme.accent_fill
                } else {
                    rgba(255, 255, 255, 0.06)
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
                .on_press(move |s: &mut DesktopState| {
                    s.viewer_slideshow_interval_s = secs;
                }),
        );
    }

    let toggle_row = |key: &'static str,
                      title: &'static str,
                      active: bool,
                      on_press: fn(&mut DesktopState)|
     -> El {
        row()
            .key(key)
            .w_full()
            .h(30.0)
            .px(8.0)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .center_y()
            .justify_between()
            .role("button")
            .label(title)
            .focusable(true)
            .press_scale(0.96)
            .hover_fill(colors.hover)
            .child(
                text(title)
                    .font(TYPE_MICRO_CONTROL)
                    .color(theme.glass_text_primary),
            )
            .child(
                el().w(30.0)
                    .h(16.0)
                    .radius(ui::RADIUS_CONTROL)
                    .px(2.0)
                    .center_y()
                    .fill(if active {
                        theme.accent_fill
                    } else {
                        rgba(255, 255, 255, 0.14)
                    })
                    .child(
                        el().size(12.0, 12.0)
                            .radius(ui::RADIUS_SMALL)
                            .ml(if active { 14.0 } else { 0.0 })
                            .fill(rgba(255, 255, 255, 0.96)),
                    ),
            )
            .on_press(on_press)
    };

    col()
        .key("viewer-slideshow-popover")
        .w(244.0)
        .padding(ui::PAD_PANEL)
        .gap(10.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(rgba(20, 21, 26, 0.94))
        .backdrop_blur(24.0)
        .border_gradient(1.0, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.05))
        .shadow(12.0, 32.0, colors.shadow)
        .anchored_fit("viewer-slideshow-options", Side::Bottom, Align::End, 6.0)
        .modal(true, |s: &mut DesktopState| {
            s.viewer_slideshow_menu_open = false;
        })
        .on_escape(|s: &mut DesktopState, _tx| {
            s.viewer_slideshow_menu_open = false;
        })
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .child(
            text(state.tr("viewer.slideshow_options"))
                .font(TYPE_BODY_SEMIBOLD)
                .color(theme.glass_text_primary),
        )
        .child(
            col()
                .gap(4.0)
                .w_full()
                .child(
                    text(state.tr("viewer.interval"))
                        .font(TYPE_MICRO)
                        .color(colors.text_secondary),
                )
                .child(interval_row),
        )
        .child(toggle_row(
            "slideshow-shuffle-toggle",
            "Shuffle order",
            state.viewer_slideshow_shuffle,
            |s| s.viewer_slideshow_shuffle = !s.viewer_slideshow_shuffle,
        ))
        .child(toggle_row(
            "slideshow-loop-toggle",
            "Loop continuously",
            state.viewer_slideshow_loop,
            |s| s.viewer_slideshow_loop = !s.viewer_slideshow_loop,
        ))
        .child(toggle_row(
            "slideshow-autohide-toggle",
            "Auto-hide controls",
            state.viewer_slideshow_auto_hide,
            |s| s.viewer_slideshow_auto_hide = !s.viewer_slideshow_auto_hide,
        ))
        .child(
            el().key("slideshow-start-stop-btn")
                .w_full()
                .h(30.0)
                .radius(7.0)
                .continuous_corners()
                .center()
                .role("button")
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.accent_fill)
                .child(
                    text(if state.viewer_slideshow {
                        "Pause Slideshow"
                    } else {
                        "Start Slideshow"
                    })
                    .font(TYPE_CONTROL_MEDIUM)
                    .color(theme.on_accent),
                )
                .on_press(|s: &mut DesktopState| {
                    s.viewer_slideshow = !s.viewer_slideshow;
                    s.viewer_slideshow_menu_open = false;
                    if s.viewer_slideshow && s.viewer_slideshow_auto_hide {
                        s.viewer_chrome_hidden = true;
                    }
                }),
        )
}

/// One control in the transport dock's second row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockCtl {
    Back10,
    Back5,
    Play,
    Fwd5,
    Fwd10,
    FrameBack,
    FrameFwd,
    Time,
    Captions,
    AbLoop,
    SpeedDown,
    Speed,
    SpeedUp,
    Loop,
    Mute,
    Volume,
    /// The funscript plugin's panel (only while the plugin is on).
    Script,
    More,
    External,
    Fullscreen,
}

/// Gap between dock controls.
const DOCK_GAP: f32 = 4.0;
/// Minimum gap between the left (transport) and right (options) groups.
const DOCK_SPACER: f32 = 8.0;
/// Horizontal padding inside the dock.
const DOCK_PAD_X: f32 = 14.0;
/// Inset of the dock from the video's edges.
const DOCK_INSET: f32 = 10.0;
/// Height of a dock control.
const DOCK_CTL_H: f32 = 26.0;
/// Approximate advance of one 11 pt tabular glyph, for sizing text controls.
const DOCK_GLYPH_W: f32 = 6.6;

/// Width of a text control showing `label`.
fn dock_text_w(label: &str, pad: f32) -> f32 {
    (label.chars().count() as f32 * DOCK_GLYPH_W + pad).ceil()
}

/// Laid-out width of `ctl` (`time_w` / `ab_w` are the measured text controls).
fn dock_ctl_w(ctl: DockCtl, time_w: f32, ab_w: f32) -> f32 {
    match ctl {
        DockCtl::Back10 | DockCtl::Fwd10 | DockCtl::Back5 | DockCtl::Fwd5 => 38.0,
        DockCtl::FrameBack | DockCtl::FrameFwd => 30.0,
        DockCtl::Play => 32.0,
        DockCtl::Time => time_w,
        DockCtl::AbLoop => ab_w,
        DockCtl::SpeedDown | DockCtl::SpeedUp => 20.0,
        DockCtl::Speed => 42.0,
        DockCtl::Loop
        | DockCtl::Mute
        | DockCtl::External
        | DockCtl::Fullscreen
        | DockCtl::Captions
        | DockCtl::More => 28.0,
        DockCtl::Script => 64.0,
        DockCtl::Volume => 64.0,
    }
}

/// Laid-out width of a run of dock controls (with the gaps between them).
fn dock_run_w(ctls: &[DockCtl], time_w: f32, ab_w: f32) -> f32 {
    let sum: f32 = ctls.iter().map(|c| dock_ctl_w(*c, time_w, ab_w)).sum();
    sum + DOCK_GAP * ctls.len().saturating_sub(1) as f32
}

/// The dock's control rows: the transport group (left) and the options group (right).
#[derive(Debug, Clone, PartialEq)]
pub struct DockLayout {
    pub left: Vec<DockCtl>,
    pub right: Vec<DockCtl>,
    /// `true` when the options sit on their own row under the transport group (a narrow but
    /// tall stage, such as a 9:16 portrait clip or the docked pane).
    pub two_rows: bool,
}

impl DockLayout {
    /// Widest row the layout needs.
    pub fn needed_w(&self, time_w: f32, ab_w: f32) -> f32 {
        if self.two_rows {
            dock_run_w(&self.left, time_w, ab_w).max(dock_run_w(&self.right, time_w, ab_w))
        } else {
            let extra_gap = if self.left.contains(&DockCtl::Time) {
                DOCK_GAP
            } else {
                0.0
            };
            dock_run_w(&self.left, time_w, ab_w)
                + dock_run_w(&self.right, time_w, ab_w)
                + DOCK_GAP
                + DOCK_SPACER
                + extra_gap
        }
    }
}

/// Fits the dock's controls to `inner_w`: one row when everything fits; otherwise, when
/// `allow_two_rows` (a tall enough stage), the options move to a second row before anything is
/// dropped. Optional controls then drop in priority order (volume slider, speed −/+, ±5 s,
/// frame step, loop, A–B, speed, ±10 s, timecode) until it fits; Play, Mute, Open in Default
/// Player and Fullscreen always stay. `compact` (the docked pane) never shows ±5 s.
pub fn dock_layout(
    inner_w: f32,
    compact: bool,
    time_w: f32,
    ab_w: f32,
    allow_two_rows: bool,
) -> DockLayout {
    use DockCtl as D;
    let mut layout = DockLayout {
        left: vec![
            D::Back10,
            D::Back5,
            D::Play,
            D::Fwd5,
            D::Fwd10,
            D::FrameBack,
            D::FrameFwd,
            D::Time,
        ],
        right: vec![
            D::Captions,
            D::AbLoop,
            D::SpeedDown,
            D::Speed,
            D::SpeedUp,
            D::Loop,
            D::Mute,
            D::Volume,
            D::More,
            D::External,
            D::Fullscreen,
        ],
        two_rows: false,
    };
    if compact {
        layout.left.retain(|c| !matches!(c, D::Back5 | D::Fwd5));
    }
    let drops: [&[DockCtl]; 11] = [
        &[],
        &[D::Volume],
        &[D::SpeedDown, D::SpeedUp],
        &[D::Back5, D::Fwd5],
        &[D::FrameBack, D::FrameFwd],
        &[D::Loop],
        &[D::AbLoop],
        &[D::Captions],
        &[D::Speed],
        &[D::Back10, D::Fwd10],
        &[D::Time],
    ];
    for group in drops {
        layout.left.retain(|c| !group.contains(c));
        layout.right.retain(|c| !group.contains(c));
        layout.two_rows = false;
        if layout.needed_w(time_w, ab_w) <= inner_w {
            return layout;
        }
        if allow_two_rows {
            layout.two_rows = true;
            if layout.needed_w(time_w, ab_w) <= inner_w {
                return layout;
            }
        }
    }
    layout
}

/// Bottom-of-video VLC/mpv-grade 2-row Liquid Glass dock: a full-width timeline (scrub with a
/// draggable playhead, A–B section highlight) over a row of transport controls (−10 s, −5 s,
/// play/pause, +5 s, +10 s, frame step, timecode) and options (A–B repeat, slow-mo/speed
/// stepper, loop, mute, volume, Open in Default Player, fullscreen). Controls collapse by
/// priority so the dock never overflows the video, from 1440×900 fullscreen to a narrow 9:16
/// portrait clip or the 380 pt docked pane. The dock swallows presses so nothing inside it
/// reaches the stage's click-to-play layer.
fn video_overlay_controls(
    item: &ItemSummary,
    state: &DesktopState,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
    stage: (f32, f32),
    surface: ViewerSurface,
    fullscreen: bool,
) -> El {
    let compact = surface == ViewerSurface::Pane;
    let stage_w = stage.0;
    let id = item.id;
    let t = transport_for(state, item);
    let ab = ab_loop_for(id);
    let dock_w = (stage_w - DOCK_INSET * 2.0).max(120.0);
    let inner_w = (dock_w - DOCK_PAD_X * 2.0).max(40.0);
    let time_label = player_ui::time_label(t.pos_ms, t.dur_ms);
    let ab_label = ab.label();
    let time_w = dock_text_w(&time_label, 8.0);
    let ab_w = dock_text_w(&ab_label, 16.0);
    // A second controls row costs ~34 pt; only take it when the picture keeps most of its
    // height (portrait clips, the docked pane), never on a short landscape strip.
    // The funscript button takes its own width from the dock (and is never dropped).
    let script_button = crate::funscript::enabled(state);
    let script_w = if script_button {
        dock_ctl_w(DockCtl::Script, 0.0, 0.0) + DOCK_GAP
    } else {
        0.0
    };
    let layout = dock_layout(inner_w - script_w, compact, time_w, ab_w, stage.1 >= 300.0);
    let DockLayout {
        left,
        mut right,
        two_rows,
    } = layout;
    if script_button {
        let at = right
            .iter()
            .position(|c| *c == DockCtl::More)
            .unwrap_or(right.len());
        right.insert(at, DockCtl::Script);
    }
    let amber = rgba(255, 196, 64, 1.0);
    let chapters = probe_chapters(state, item, t.dur_ms);
    let pins = state.comment_time_pins(item.id);

    let text_btn = |key: &'static str, label: &str, help: &str, w: f32| -> El {
        el().key(key)
            .w(w)
            .h(DOCK_CTL_H)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .center()
            .role("button")
            .label(help.to_string())
            .help(help.to_string())
            .focusable(true)
            .press_scale(0.96)
            .hover_fill(colors.hover)
            .child(
                text(label.to_string())
                    .font(TYPE_MICRO_TABULAR)
                    .color(theme.glass_text_secondary),
            )
    };
    let icon_btn = |key: &'static str, help: &str, glyph: &'static Icon, tint: Color| -> El {
        el().key(key)
            .size(28.0, DOCK_CTL_H)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .center()
            .role("button")
            .label(help.to_string())
            .help(help.to_string())
            .focusable(true)
            .press_scale(0.96)
            .hover_fill(colors.hover)
            .child(icon(glyph, ui::ICON_INLINE).color(tint))
    };

    let build = |ctl: DockCtl| -> El {
        let w = dock_ctl_w(ctl, time_w, ab_w);
        match ctl {
            DockCtl::Back10 => text_btn("viewer-skip-back", "−10s", "Back 10s (J / Alt+←)", w)
                .on_press(|s: &mut DesktopState| {
                    seek_active_video_by(s, -10_000);
                }),
            DockCtl::Back5 => text_btn("viewer-skip-back-5", "−5s", "Back 5s (←)", w).on_press(
                |s: &mut DesktopState| {
                    seek_active_video_by(s, -5_000);
                },
            ),
            DockCtl::Fwd5 => text_btn("viewer-skip-fwd-5", "+5s", "Forward 5s (→)", w).on_press(
                |s: &mut DesktopState| {
                    seek_active_video_by(s, 5_000);
                },
            ),
            DockCtl::Fwd10 => text_btn("viewer-skip-fwd", "+10s", "Forward 10s (L / Alt+→)", w)
                .on_press(|s: &mut DesktopState| {
                    seek_active_video_by(s, 10_000);
                }),
            DockCtl::FrameBack => text_btn("viewer-step-back", "−1f", "Previous frame (,)", w)
                .on_press(|s: &mut DesktopState| {
                    step_active_video_frame(s, -1);
                }),
            DockCtl::FrameFwd => text_btn("viewer-step-fwd", "+1f", "Next frame (. / E)", w)
                .on_press(|s: &mut DesktopState| {
                    step_active_video_frame(s, 1);
                }),
            DockCtl::Play => {
                let label = if t.playing {
                    "Pause (Space)"
                } else {
                    "Play (Space)"
                };
                el().key("viewer-play")
                    .size(w, DOCK_CTL_H + 2.0)
                    .radius(ui::RADIUS_CONTROL)
                    .continuous_corners()
                    .center()
                    .role("button")
                    .label(label)
                    .help(label)
                    .focusable(true)
                    .press_scale(0.96)
                    .fill(rgba(255, 255, 255, 0.10))
                    .hover_fill(colors.hover)
                    .child(
                        icon(
                            if t.playing {
                                &assets::PAUSE_FILLED
                            } else {
                                &assets::PLAY_FILLED
                            },
                            14.0,
                        )
                        .color(theme.glass_text_primary),
                    )
                    .on_press(|s: &mut DesktopState| {
                        toggle_active_video_playback(s);
                    })
            }
            DockCtl::Time => el()
                .key("viewer-timecode")
                .w(w)
                .h(DOCK_CTL_H)
                .radius(ui::RADIUS_SMALL)
                .center()
                .role("button")
                .label("Elapsed or remaining time (T)")
                .help("Click to switch between total and remaining time (T)")
                .focusable(true)
                .hover_fill(colors.hover)
                .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                    player_ui::run(s, tx, player_ui::Act::ToggleTimeMode);
                })
                .child(
                    text(time_label.clone())
                        .key("viewer-position")
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.glass_text_secondary),
                ),
            DockCtl::AbLoop => {
                let active = ab != AbLoop::Off;
                let help = match ab {
                    AbLoop::Off => "A–B repeat: set A (Shift+L / B)",
                    AbLoop::A { .. } => "A–B repeat: set B (Shift+L / B)",
                    AbLoop::Looping { .. } => "A–B repeat: clear (Shift+L / B)",
                };
                el().key("viewer-ab-loop")
                    .w(w)
                    .h(DOCK_CTL_H)
                    .radius(ui::RADIUS_SMALL)
                    .continuous_corners()
                    .center()
                    .role("button")
                    .label(help)
                    .help(help)
                    .focusable(true)
                    .press_scale(0.96)
                    .fill(if matches!(ab, AbLoop::Looping { .. }) {
                        rgba(255, 196, 64, 0.18)
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover_fill(colors.hover)
                    .child(
                        text(ab_label.clone())
                            .key("viewer-ab-label")
                            .font(TYPE_MICRO_TABULAR)
                            .color(if active {
                                amber
                            } else {
                                theme.glass_text_secondary
                            }),
                    )
                    .on_press(|s: &mut DesktopState| {
                        cycle_active_video_ab_loop(s);
                    })
            }
            DockCtl::Captions => icon_btn(
                "viewer-captions",
                "Subtitles (V)",
                &assets::CAPTIONS,
                if player_ui::subtitles_active() {
                    theme.accent
                } else {
                    colors.text_secondary
                },
            )
            .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                player_ui::run(s, tx, player_ui::Act::ToggleMenu(player_ui::Menu::Captions));
            }),
            DockCtl::Script => {
                let active = crate::funscript::ui::dock_active();
                row()
                    .key("viewer-funscript")
                    .w(w)
                    .h(DOCK_CTL_H)
                    .px(7.0)
                    .gap(4.0)
                    .radius(ui::RADIUS_SMALL)
                    .continuous_corners()
                    .center()
                    .role("button")
                    .label("Funscript: script, sync and devices")
                    .help("Funscript: script, sync and devices")
                    .focusable(true)
                    .press_scale(0.96)
                    .fill(if active {
                        theme.accent.alpha(0.20)
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover_fill(colors.hover)
                    .child(icon(&assets::BOLT, 13.0).color(if active {
                        theme.accent
                    } else {
                        colors.text_secondary
                    }))
                    .child(text("Script").font(TYPE_MICRO_CONTROL).color(if active {
                        theme.accent
                    } else {
                        theme.glass_text_secondary
                    }))
                    .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                        player_ui::run(s, tx, player_ui::Act::ToggleFunscript);
                    })
            }
            DockCtl::More => icon_btn(
                "viewer-more",
                "More: save frame, stats, shortcuts, fill, aspect",
                &assets::DOTS_THREE,
                colors.text_secondary,
            )
            .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                player_ui::run(s, tx, player_ui::Act::ToggleMenu(player_ui::Menu::More));
            }),
            DockCtl::SpeedDown => text_btn("viewer-speed-down", "−", "Slower ([)", w).on_press(
                |s: &mut DesktopState| {
                    step_active_video_rate(s, -1);
                },
            ),
            DockCtl::SpeedUp => text_btn("viewer-speed-up", "+", "Faster (])", w).on_press(
                |s: &mut DesktopState| {
                    step_active_video_rate(s, 1);
                },
            ),
            DockCtl::Speed => {
                let off_normal = (t.rate - 1.0).abs() > 0.001;
                el().key("viewer-speed")
                    .w(w)
                    .h(DOCK_CTL_H)
                    .radius(ui::RADIUS_SMALL)
                    .continuous_corners()
                    .center()
                    .role("button")
                    .label("Playback speed")
                    .help("Speed menu — right-click resets to 1× ([ / ] / Backspace)")
                    .focusable(true)
                    .press_scale(0.96)
                    .hover_fill(colors.hover)
                    .child(
                        text(format_rate(t.rate))
                            .key("viewer-speed-label")
                            .font(TYPE_MICRO_CONTROL)
                            .color(if off_normal {
                                theme.accent
                            } else {
                                theme.glass_text_secondary
                            }),
                    )
                    .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                        player_ui::run(s, tx, player_ui::Act::ToggleMenu(player_ui::Menu::Speed));
                    })
                    .on_secondary_press(|s: &mut DesktopState, _p, _tx: &mut Tx| {
                        set_active_video_rate(s, 1.0);
                    })
            }
            DockCtl::Loop => icon_btn(
                "viewer-loop",
                if t.looping {
                    "Loop video (on)"
                } else {
                    "Loop video (off)"
                },
                &assets::REPEAT,
                if t.looping {
                    theme.accent
                } else {
                    colors.text_secondary
                },
            )
            .on_press(|s: &mut DesktopState| {
                toggle_active_video_looping(s);
            }),
            DockCtl::Mute => icon_btn(
                "viewer-mute",
                if t.muted { "Unmute (M)" } else { "Mute (M)" },
                if t.muted || t.volume <= 0.01 {
                    &assets::VOLUME_OFF
                } else {
                    &assets::VOLUME_ON
                },
                if t.muted {
                    colors.text_secondary
                } else {
                    theme.glass_text_primary
                },
            )
            .on_press(|s: &mut DesktopState| {
                toggle_active_video_mute(s);
            }),
            DockCtl::Volume => volume_slider(t, w, theme, colors),
            DockCtl::External => icon_btn(
                "viewer-video-external",
                "Open in Default Player",
                &assets::EXTERNAL_LINK,
                colors.text_secondary,
            )
            .on_press(move |s: &mut DesktopState, tx: &mut Tx| {
                open_item_external(s, tx, id);
            }),
            DockCtl::Fullscreen => {
                let help = if compact {
                    "Open full viewer"
                } else if fullscreen {
                    "Exit fullscreen (F)"
                } else {
                    "Enter fullscreen (F)"
                };
                icon_btn(
                    "viewer-video-fullscreen",
                    help,
                    if fullscreen {
                        &assets::FULLSCREEN_EXIT
                    } else {
                        &assets::FULLSCREEN_ENTER
                    },
                    if fullscreen {
                        theme.accent
                    } else {
                        colors.text_secondary
                    },
                )
                .on_press(move |state: &mut DesktopState, tx: &mut Tx| {
                    surface.toggle_video_fullscreen(state, tx, fullscreen);
                })
            }
        }
    };

    // Split timecode from the transport buttons (−10s, −5s, Play, +5s, +10s, −1f, +1f) so the
    // transport cluster sits dead-center across the dock in both single-row and two-row layouts.
    let time_ctls: Vec<DockCtl> = left
        .iter()
        .copied()
        .filter(|c| *c == DockCtl::Time)
        .collect();
    let transport_ctls: Vec<DockCtl> = left
        .iter()
        .copied()
        .filter(|c| *c != DockCtl::Time)
        .collect();
    let transport_cluster = row()
        .key("viewer-transport-center")
        .h(DOCK_CTL_H + 2.0)
        .gap(DOCK_GAP)
        .items_center()
        .children(transport_ctls.iter().map(|c| build(*c)));

    let controls = if two_rows {
        col()
            .key("viewer-transport-rows")
            .w(inner_w)
            .gap(4.0)
            .child(
                row()
                    .key("viewer-transport-row")
                    .w(inner_w)
                    .h(DOCK_CTL_H + 2.0)
                    .gap(DOCK_GAP)
                    .items_center()
                    .justify_center()
                    .child(transport_cluster)
                    .children(time_ctls.iter().map(|c| build(*c))),
            )
            .child(
                row()
                    .key("viewer-transport-options")
                    .w(inner_w)
                    .h(DOCK_CTL_H + 2.0)
                    .gap(DOCK_GAP)
                    .items_center()
                    .justify_center()
                    .children(right.iter().map(|c| build(*c))),
            )
    } else {
        let time_run_w = dock_run_w(&time_ctls, time_w, ab_w);
        let center_run_w = dock_run_w(&transport_ctls, time_w, ab_w);
        let right_run_w = dock_run_w(&right, time_w, ab_w);
        // When both sides fit in equal halves flanking the center cluster, give left and right
        // identical widths so `viewer-transport-center` sits mathematically dead-center.
        let equal_side_needed = time_run_w.max(right_run_w) * 2.0 + center_run_w + 2.0 * DOCK_GAP;
        if equal_side_needed <= inner_w {
            let side_w = ((inner_w - center_run_w - 2.0 * DOCK_GAP) * 0.5).max(0.0);
            row()
                .key("viewer-transport-row")
                .w(inner_w)
                .h(DOCK_CTL_H + 2.0)
                .gap(DOCK_GAP)
                .items_center()
                .child(
                    row()
                        .key("viewer-transport-left")
                        .w(side_w)
                        .h(DOCK_CTL_H + 2.0)
                        .gap(DOCK_GAP)
                        .items_center()
                        .justify_start()
                        .children(time_ctls.iter().map(|c| build(*c))),
                )
                .child(transport_cluster)
                .child(
                    row()
                        .key("viewer-transport-right")
                        .w(side_w)
                        .h(DOCK_CTL_H + 2.0)
                        .gap(DOCK_GAP)
                        .items_center()
                        .justify_end()
                        .children(right.iter().map(|c| build(*c))),
                )
        } else {
            let mut r = row()
                .key("viewer-transport-row")
                .w(inner_w)
                .h(DOCK_CTL_H + 2.0)
                .gap(DOCK_GAP)
                .items_center()
                .children(time_ctls.iter().map(|c| build(*c)));
            if !time_ctls.is_empty() {
                r = r.child(el().key("viewer-transport-spacer-l").grow(1.0).min_w(0.0));
            }
            r.child(transport_cluster)
                .child(
                    el().key("viewer-transport-spacer")
                        .grow(1.0)
                        .min_w((DOCK_SPACER - DOCK_GAP).max(0.0)),
                )
                .children(right.iter().map(|c| build(*c)))
        }
    };

    let dock = col()
        .key("viewer-transport-capsule")
        .w(dock_w)
        .px(DOCK_PAD_X)
        .pt(8.0)
        .pb(8.0)
        .gap(ui::GAP_INLINE)
        .fill(rgba(14, 15, 20, 0.84))
        .border_gradient(1.0, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.05))
        .backdrop_blur(24.0)
        .radius(14.0)
        .continuous_corners()
        .clip_rounded(14.0)
        .shadow(10.0, 28.0, colors.shadow)
        // Swallow presses and wheel ticks on the dock so they never reach the video stage.
        .on_press(|_s: &mut DesktopState| {})
        .on_wheel(|_s: &mut DesktopState, _ev: WheelEvent, _tx: &mut Tx| true)
        .child(timeline(
            id, t, ab, &chapters, &pins, inner_w, theme, colors,
        ))
        .child(controls);

    el().key("viewer-transport")
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .pt(28.0)
        .pb(DOCK_INSET)
        .px(DOCK_INSET)
        .linear_gradient(PI, [(0.0, rgba(0, 0, 0, 0.0)), (1.0, rgba(0, 0, 0, 0.72))])
        .center()
        .raise()
        .on_press(|_s: &mut DesktopState| {})
        .child(dock)
}

/// Chapter positions of the clip as fractions, once `ffprobe` has read them (none until then).
fn probe_chapters(state: &DesktopState, item: &ItemSummary, dur_ms: u64) -> Vec<f32> {
    player_ui::probe_for(state, item.id)
        .map(|info| player_ui::chapter_fractions(&info, dur_ms))
        .unwrap_or_default()
}

/// Dock volume slider: press or drag sets the volume (persisted on release).
fn volume_slider(t: Transport, width: f32, theme: &PhoenixTheme, colors: &ViewerColors) -> El {
    let eff = if t.muted {
        0.0
    } else {
        t.volume.clamp(0.0, 1.0)
    };
    el().key("viewer-volume-bar")
        .w(width)
        .h(DOCK_CTL_H)
        .center_y()
        .role("slider")
        .label("Volume")
        .help(format!("Volume {:.0}% (↑ / ↓)", eff * 100.0))
        .focusable(true)
        .on_drag(|s: &mut DesktopState, drag: &mut Drag, _tx| {
            if drag.w.is_finite() && drag.w > 0.0 && !drag.cancelled() {
                set_video_volume(s, drag.x / drag.w, matches!(drag.phase, Phase::Up));
            }
        })
        .on_any_press(
            |s: &mut DesktopState, btn: PointerButton, ev: PointerEvent, _tx| {
                // `on_any_press` observes every press in the window: only act inside the bar.
                if btn == PointerButton::Primary
                    && ev.w > 0.0
                    && (0.0..=ev.w).contains(&ev.x)
                    && (0.0..=ev.h).contains(&ev.y)
                {
                    set_video_volume(s, ev.x / ev.w, true);
                }
            },
        )
        .child(
            el().w(width)
                .h(4.0)
                .radius(2.0)
                .clip_rounded(2.0)
                .fill(colors.track)
                .child(el().w(width * eff).h_full().fill(theme.accent)),
        )
}

/// Height of the timeline hit target.
const TIMELINE_H: f32 = 20.0;
/// Playhead knob diameter.
const PLAYHEAD: f32 = 12.0;

/// Full-width timeline: a 4 pt rail (6 pt on hover) with the played part, the A–B section
/// highlight and gold A / B ticks, and a white playhead knob. Pressing seeks exactly; dragging
/// scrubs with keyframe seeks and lands exactly on release, while the knob follows the pointer
/// (not the still-seeking player) so it never snaps back. Time comments sit above the rail as
/// pins (`(ms, text, selected)`); a press near one seeks exactly to it.
#[allow(clippy::too_many_arguments)]
fn timeline(
    id: ItemId,
    t: Transport,
    ab: AbLoop,
    chapters: &[f32],
    pins: &[(u64, String, bool)],
    width: f32,
    theme: &PhoenixTheme,
    colors: &ViewerColors,
) -> El {
    let duration = t.dur_ms;
    let drag_frac = SCRUB_DRAG.with(|c| c.get().filter(|(i, _)| *i == id).map(|(_, f)| f));
    let progress = drag_frac.unwrap_or(if duration > 0 {
        (t.pos_ms as f32 / duration as f32).clamp(0.0, 1.0)
    } else {
        0.0
    });
    let hover = TIMELINE_HOVER.with(Cell::get) || drag_frac.is_some();
    let rail_h = if hover { 6.0 } else { 4.0 };
    let rail_top = (TIMELINE_H - rail_h) / 2.0;
    let frac_of = |ms: u64| -> f32 {
        if duration > 0 {
            (ms as f32 / duration as f32).clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let amber = rgba(255, 196, 64, 1.0);

    let mut rail = el()
        .key("viewer-progress-rail")
        .pin(Some(0.0), Some(rail_top), None, None)
        .w(width)
        .h(rail_h)
        .radius(rail_h / 2.0)
        .clip_rounded(rail_h / 2.0)
        .fill(colors.track)
        .child(
            el().key("viewer-progress-fill")
                .pin(Some(0.0), Some(0.0), None, None)
                .w(width * progress)
                .h(rail_h)
                .fill(theme.accent),
        );
    if let AbLoop::Looping { a_ms, b_ms } = ab {
        let (a, b) = (frac_of(a_ms) * width, frac_of(b_ms) * width);
        rail = rail.child(
            el().key("viewer-ab-segment")
                .pin(Some(a), Some(0.0), None, None)
                .w((b - a).max(1.0))
                .h(rail_h)
                .fill(rgba(255, 196, 64, 0.55)),
        );
    }

    for (i, frac) in chapters.iter().enumerate() {
        // A thin dark notch where each chapter starts.
        rail = rail.child(
            el().key(format!("viewer-chapter-{i}"))
                .pin(Some((frac * width - 1.0).max(0.0)), Some(0.0), None, None)
                .w(2.0)
                .h(rail_h)
                .fill(rgba(0, 0, 0, 0.55)),
        );
    }

    // The funscript plugin's speed heatmap sits above the rail.
    let heat = crate::funscript::ui::heat_segments(duration, width);
    let pin_ms: Vec<u64> = pins.iter().map(|(ms, _, _)| *ms).collect();
    let comment_pins: Vec<El> = pins
        .iter()
        .enumerate()
        .map(|(i, (ms, note, selected))| {
            let size = if *selected { 8.0 } else { 6.0 };
            let x = (frac_of(*ms) * width - size / 2.0).clamp(0.0, (width - size).max(0.0));
            el().key(format!("viewer-comment-pin-{i}"))
                .pin(Some(x), Some(0.0), None, None)
                .size(size, size)
                .radius(size / 2.0)
                .fill(if *selected { theme.accent } else { amber })
                .border(1.0, rgba(0, 0, 0, 0.55))
                .label(format!(
                    "Comment at {}: {note}",
                    crate::comments_ui::format_seconds(*ms as f64 / 1000.0)
                ))
                .help(note.clone())
        })
        .collect();

    let mut track = el()
        .key("viewer-progress")
        .w(width)
        .h(TIMELINE_H)
        .role("slider")
        .label("Seek")
        .help("Click or drag to seek")
        .focusable(true)
        .on_hover_change(|_s: &mut DesktopState, over: bool, _tx: &mut Tx| {
            TIMELINE_HOVER.with(|c| c.set(over));
            if !over {
                player_ui::clear_hover();
            }
        })
        .on_pointer_move_local(
            move |_s: &mut DesktopState, ev: PointerEvent, _tx: &mut Tx| {
                player_ui::set_hover(id, ev.x, ev.w);
            },
        )
        .on_drag(move |state: &mut DesktopState, drag: &mut Drag, _tx| {
            if drag.cancelled() {
                SCRUB_DRAG.with(|c| c.set(None));
                SCRUB_DRAG_MOVED.with(|c| c.set(false));
                return;
            }
            if !(drag.w.is_finite() && drag.w > 0.0) {
                return;
            }
            let frac = (drag.x / drag.w).clamp(0.0, 1.0);
            match drag.phase {
                Phase::Down => {
                    // Single exact seek on initial press (with comment-pin snap), avoiding the
                    // exact -> fast-keyframe -> exact triple-seek that caused seek flicker.
                    let ms = crate::comments_ui::snap_to_pin(drag.x, drag.w, &pin_ms, duration)
                        .unwrap_or_else(|| (f64::from(frac) * duration as f64).round() as u64);
                    SCRUB_DRAG.with(|c| c.set(Some((id, frac))));
                    SCRUB_DRAG_MOVED.with(|c| c.set(false));
                    LAST_FAST_SEEK.with(|c| c.set(Some(std::time::Instant::now())));
                    seek_item_to(state, id, duration, ms, true);
                }
                Phase::Move => {
                    let prev_frac = SCRUB_DRAG.with(|c| c.get().map(|(_, f)| f)).unwrap_or(frac);
                    if (frac - prev_frac).abs() <= 0.002 {
                        return;
                    }
                    SCRUB_DRAG.with(|c| c.set(Some((id, frac))));
                    SCRUB_DRAG_MOVED.with(|c| c.set(true));
                    // Throttle fast keyframe seeks during drag so the decoder queue never thrashes.
                    let now = std::time::Instant::now();
                    let due = LAST_FAST_SEEK.with(|c| {
                        c.get().is_none_or(|at| {
                            now.duration_since(at) >= std::time::Duration::from_millis(60)
                        })
                    });
                    if due {
                        LAST_FAST_SEEK.with(|c| c.set(Some(now)));
                        let ms = (f64::from(frac) * duration as f64).round() as u64;
                        seek_item_to(state, id, duration, ms, false);
                    }
                }
                Phase::Up => {
                    let moved = SCRUB_DRAG_MOVED.with(|c| c.replace(false));
                    SCRUB_DRAG.with(|c| c.set(None));
                    if moved {
                        let ms = (f64::from(frac) * duration as f64).round() as u64;
                        seek_item_to(state, id, duration, ms, true);
                    }
                }
            }
        })
        .child(rail)
        .children(heat)
        .children(comment_pins);

    if let Some(a_ms) = ab.a_ms() {
        let x = (frac_of(a_ms) * width - 1.0).clamp(0.0, width - 2.0);
        track = track.child(
            el().key("viewer-ab-marker-a")
                .pin(Some(x), Some(3.0), None, None)
                .w(2.0)
                .h(TIMELINE_H - 6.0)
                .radius(1.0)
                .fill(amber),
        );
    }
    if let AbLoop::Looping { b_ms, .. } = ab {
        let x = (frac_of(b_ms) * width - 1.0).clamp(0.0, width - 2.0);
        track = track.child(
            el().key("viewer-ab-marker-b")
                .pin(Some(x), Some(3.0), None, None)
                .w(2.0)
                .h(TIMELINE_H - 6.0)
                .radius(1.0)
                .fill(amber),
        );
    }
    let knob = if hover { PLAYHEAD + 2.0 } else { PLAYHEAD };
    let knob_x = (width * progress - knob / 2.0).clamp(0.0, (width - knob).max(0.0));
    track.child(
        el().key("viewer-progress-thumb")
            .pin(Some(knob_x), Some((TIMELINE_H - knob) / 2.0), None, None)
            .size(knob, knob)
            .radius(knob / 2.0)
            .fill(rgba(255, 255, 255, 1.0))
            .shadow(2.0, 6.0, rgba(0, 0, 0, 0.45)),
    )
}

// ---------------------------------------------------------------------------
// Cover gradients
// ---------------------------------------------------------------------------

const COVER_PALETTE: [(Color, Color); 6] = [
    (rgba(58, 96, 148, 1.0), rgba(20, 31, 50, 1.0)),
    (rgba(138, 82, 98, 1.0), rgba(45, 27, 35, 1.0)),
    (rgba(78, 106, 88, 1.0), rgba(24, 38, 32, 1.0)),
    (rgba(110, 88, 140, 1.0), rgba(35, 28, 50, 1.0)),
    (rgba(150, 112, 62, 1.0), rgba(46, 34, 22, 1.0)),
    (rgba(66, 104, 112, 1.0), rgba(21, 35, 38, 1.0)),
];

fn palette_stops(item: &ItemSummary) -> [(f32, Color); 2] {
    match item.palettes.as_slice() {
        [first, second, ..] => [
            (0.0, rgba(first.r, first.g, first.b, 1.0)),
            (1.0, rgba(second.r, second.g, second.b, 1.0)),
        ],
        [only] => {
            let color = rgba(only.r, only.g, only.b, 1.0);
            [(0.0, color), (1.0, shade(color, 0.55))]
        }
        [] => palette_stops_for(item.id.0),
    }
}

fn palette_stops_for(index: u32) -> [(f32, Color); 2] {
    let (top, bottom) = COVER_PALETTE[index as usize % COVER_PALETTE.len()];
    [(0.0, top), (1.0, bottom)]
}

fn shade(color: Color, factor: f32) -> Color {
    Color {
        r: color.r * factor,
        g: color.g * factor,
        b: color.b * factor,
        a: color.a,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::edit::{KeyOutcome, StageBackground, key_core};
    use super::*;
    use crate::crop_geom::{self, AspectPreset, PxRect};
    use phoenix_core::{ContentRating, ItemEdit};
    use rune::{Env, Runtime};

    fn summary(id: u32, kind: MediaKind, duration_ms: Option<u64>) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: format!("clip {id}"),
            ext: if kind == MediaKind::Video {
                "mp4".to_string()
            } else {
                "png".to_string()
            },
            kind,
            size_bytes: 1_048_576,
            width: 2160,
            height: 3840,
            duration_ms,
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

    /// A window of 12 mixed items with item 4 selected.
    fn viewer_state(kind: MediaKind) -> DesktopState {
        let mut state = DesktopState {
            viewer_open: true,
            ..DesktopState::default()
        };
        state.set_window_items(
            (0..12)
                .map(|id| {
                    let item_kind = if kind == MediaKind::Video && id == 4 {
                        MediaKind::Video
                    } else {
                        MediaKind::Image
                    };
                    let duration = (item_kind == MediaKind::Video).then_some(60_000);
                    summary(id, item_kind, duration)
                })
                .collect(),
        );
        state.selected_item = Some(ItemId(4));
        state
    }

    fn video_state() -> DesktopState {
        viewer_state(MediaKind::Video)
    }

    fn view(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        let theme = PhoenixTheme::for_mode(state.dark);
        viewer_view(state, &theme, cx)
    }

    fn runtime(state: DesktopState) -> Runtime<DesktopState> {
        reset_playback_sessions();
        let mut rt = Runtime::new(state, view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt.find(key).expect("control is presented and findable");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
    }

    fn transform(rt: &mut Runtime<DesktopState>, key: &str) {
        if rt.state.viewer_edit.menu.is_none() {
            click(rt, "viewer-transform");
            settle(rt);
        }
        click(rt, key);
        assert_eq!(rt.state.viewer_edit.menu.is_none(), key == "viewer-crop");
    }

    fn dismiss_transform(rt: &mut Runtime<DesktopState>) {
        rt.key(key(rune::Key::Escape));
        settle(rt);
        assert!(!shown(rt, "viewer-transform-popover"));
    }

    fn element(rt: &Runtime<DesktopState>, key: &str) -> rune::ElementInfo {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} is presented"))
    }

    /// Runs a second of frames so presence transitions and style springs settle, the way the
    /// chrome looks to a person once a press has finished animating.
    fn settle(rt: &mut Runtime<DesktopState>) {
        for _ in 0..20 {
            rt.frame(0.05);
        }
    }

    /// Whether `key` is drawn and not on its way out. [`Runtime::presented`] keeps listing an
    /// element while its exit transition runs, so a dismissed pane still reports a box there.
    fn shown(rt: &Runtime<DesktopState>, key: &str) -> bool {
        rt.elements()
            .iter()
            .any(|element| element.key.as_deref() == Some(key) && !element.exiting)
    }

    // ---- zoom / pan math ----

    #[test]
    fn zoom_steps_clamp_to_the_supported_range() {
        assert_eq!(clamp_zoom(1.0), 1.0);
        assert_eq!(clamp_zoom(0.0), VIEWER_MIN_ZOOM);
        assert_eq!(clamp_zoom(100.0), VIEWER_MAX_ZOOM);
        assert_eq!(clamp_zoom(f32::NAN), 1.0);
        assert_eq!(clamp_zoom(f32::INFINITY), 1.0);

        assert!((zoom_in(1.0) - VIEWER_ZOOM_STEP).abs() < 1e-6);
        assert!((zoom_out(1.0) - 1.0 / VIEWER_ZOOM_STEP).abs() < 1e-6);

        let mut zoom = 1.0;
        for _ in 0..64 {
            zoom = zoom_in(zoom);
        }
        assert_eq!(zoom, VIEWER_MAX_ZOOM);

        let mut zoom = 1.0;
        for _ in 0..64 {
            zoom = zoom_out(zoom);
        }
        assert_eq!(zoom, VIEWER_MIN_ZOOM);

        assert_eq!(zoom_fit(), 1.0);
    }

    #[test]
    fn clamp_pan_keeps_the_media_over_its_stage() {
        let stage = (1000.0, 600.0);

        // At fit zoom the media exactly covers the stage: no offset is allowed.
        assert_eq!(clamp_pan((120.0, -80.0), 1.0, stage), (0.0, 0.0));
        assert_eq!(clamp_pan((120.0, -80.0), 0.5, stage), (0.0, 0.0));

        // At 2x each side overflows by half the stage, and that is the pan limit.
        assert_eq!(
            clamp_pan((10_000.0, -10_000.0), 2.0, stage),
            (500.0, -300.0)
        );
        assert_eq!(
            clamp_pan((-10_000.0, 10_000.0), 2.0, stage),
            (-500.0, 300.0)
        );

        // Values inside the limit pass through untouched.
        assert_eq!(clamp_pan((120.0, -80.0), 2.0, stage), (120.0, -80.0));

        // Non-finite offsets centre rather than fling the media away.
        assert_eq!(clamp_pan((f32::NAN, f32::INFINITY), 4.0, stage), (0.0, 0.0));
    }

    #[test]
    fn stage_bounds_only_reserve_the_docked_inspector() {
        let window = (1440.0, 900.0);
        assert_eq!(stage_bounds(window, 0.0), window);
        assert_eq!(stage_bounds(window, 320.0), (1120.0, 900.0));
        assert_eq!(stage_bounds((80.0, 40.0), 320.0), (0.0, 40.0));
    }

    // ---- playback ----

    #[test]
    fn playback_scrub_clamps_to_the_clip() {
        let mut playback = PlaybackState::for_duration(60_000);
        assert_eq!(playback.progress(), 0.0);

        assert_eq!(playback.scrub_to(15_000), 15_000);
        assert!((playback.progress() - 0.25).abs() < 1e-6);

        assert_eq!(playback.scrub_to(120_000), 60_000);
        assert_eq!(playback.progress(), 1.0);

        assert_eq!(playback.scrub_fraction(0.5), 30_000);
        assert_eq!(playback.scrub_fraction(-1.0), 0);
        assert_eq!(playback.scrub_fraction(2.0), 60_000);
        assert_eq!(playback.scrub_fraction(f32::NAN), 0);

        let mut empty = PlaybackState::default();
        assert_eq!(empty.scrub_fraction(0.75), 0);
        assert_eq!(empty.progress(), 0.0);
    }

    #[test]
    fn playback_toggle_restarts_and_ignores_empty_clips() {
        let mut playback = PlaybackState::for_duration(60_000);
        assert!(playback.toggle());
        assert!(playback.playing);
        assert!(!playback.toggle());
        assert!(!playback.playing);

        playback.scrub_to(60_000);
        assert!(playback.toggle());
        assert_eq!(playback.position_ms, 0, "reaching the end starts over");

        let mut empty = PlaybackState::default();
        assert!(!empty.toggle());
        assert!(!empty.playing);
    }

    #[test]
    fn playback_rate_and_mute_follow_the_transport_contract() {
        let mut playback = PlaybackState::default();
        assert_eq!(playback.set_rate(2.0), 2.0);
        assert_eq!(playback.set_rate(0.01), MIN_PLAYBACK_RATE);
        assert_eq!(playback.set_rate(100.0), MAX_PLAYBACK_RATE);
        assert_eq!(playback.set_rate(f32::NAN), 1.0);

        assert!(!playback.muted);
        playback.set_muted(true);
        assert!(playback.muted);
    }

    #[test]
    fn playback_advance_respects_rate_and_stops_at_the_end() {
        let mut playback = PlaybackState::for_duration(10_000);
        playback.set_rate(2.0);
        playback.toggle();

        assert_eq!(playback.advance(1_000), 2_000);
        assert_eq!(playback.advance(100_000), 10_000);
        assert!(!playback.playing, "the transport stops at the end");

        let mut paused = PlaybackState::for_duration(10_000);
        assert_eq!(paused.advance(1_000), 0);
    }

    #[test]
    fn headless_backend_implements_the_trait() {
        let mut backend = HeadlessPlayback::new(30_000);
        assert!(!backend.state().playing);

        backend.play();
        assert!(backend.state().playing);
        backend.scrub_to(90_000);
        assert_eq!(backend.state().position_ms, 30_000);
        backend.pause();
        assert!(!backend.state().playing);
        backend.toggle();
        assert!(backend.state().playing);
        backend.set_rate(8.0);
        assert_eq!(backend.state().rate, MAX_PLAYBACK_RATE);
        backend.set_muted(true);
        assert!(backend.state().muted);

        let mut empty = HeadlessPlayback::new(0);
        empty.play();
        assert!(!empty.state().playing);
    }

    #[test]
    fn timecode_formats_minutes_and_hours() {
        assert_eq!(format_timecode(0), "0:00");
        assert_eq!(format_timecode(34_000), "0:34");
        assert_eq!(format_timecode(2 * 60_000 + 5_000), "2:05");
        assert_eq!(format_timecode(3_600_000 + 62_000), "1:01:02");
    }

    // ---- headless interaction ----

    #[test]
    fn renders_full_bleed_viewer_chrome_headless() {
        let rt = runtime(video_state());

        for key in [
            "viewer",
            "viewer-content",
            "viewer-stage",
            "viewer-prev",
            "viewer-next",
            "viewer-media-stage",
            "viewer-media",
            "viewer-top-bar",
            "viewer-close",
            "viewer-title",
            "viewer-meta",
            "viewer-actions",
            "viewer-slideshow",
            "viewer-compare",
            "viewer-fav",
            "viewer-reveal",
            "viewer-open-external",
            "viewer-inspector-toggle",
            "viewer-fullscreen",
            "viewer-filmstrip",
            "filmstrip-0",
            "filmstrip-4",
            "filmstrip-10",
            "viewer-transport",
            "viewer-play",
            "viewer-position",
            "viewer-progress",
            "viewer-timecode",
        ] {
            assert!(rt.presented(key).is_some(), "{key} is presented");
        }

        assert_eq!(element(&rt, "viewer-title").text.as_deref(), Some("clip 4"));
        assert!(
            element(&rt, "viewer-meta")
                .text
                .as_deref()
                .unwrap_or_default()
                .contains("2160 × 3840"),
            "dimensions are shown in the top bar"
        );
        for key in IMAGE_TOOL_BUTTONS {
            assert!(rt.presented(key).is_none(), "{key} is hidden on a video");
        }
    }

    #[test]
    fn top_bar_clears_the_window_controls_and_drags_the_window() {
        const CAPTION: f32 = 138.0;
        const LIGHTS: f32 = 78.0;
        let mut insets = rune::ChromeInsets::default();
        insets.leading = LIGHTS;
        insets.trailing = CAPTION;
        insets.height = TOP_BAR_HEIGHT;
        let window_w = 1440.0;

        let with_insets = |state: DesktopState| {
            reset_playback_sessions();
            let mut rt = Runtime::new(state, view, (window_w, 900.0), Env::new(true, 1.0));
            rt.set_chrome_insets(insets);
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
            rt
        };

        // No docked inspector: the bar owns both corners.
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_inspector_open = false;
        let mut rt = with_insets(state);
        let close = element(&rt, "viewer-close").rect;
        assert!(
            close[0] >= LIGHTS - 0.5,
            "Close starts at {}, under the traffic lights",
            close[0]
        );
        let fullscreen = element(&rt, "viewer-fullscreen").rect;
        assert!(
            fullscreen[0] + fullscreen[2] <= window_w - CAPTION + 0.5,
            "Fullscreen ends at {}, under the caption buttons from {}",
            fullscreen[0] + fullscreen[2],
            window_w - CAPTION
        );

        let (x, y) = rt.find("viewer-title").expect("title");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        if cfg!(all(unix, not(target_os = "macos"))) {
            rt.pointer_move(x + 10.0, y);
        }
        assert_eq!(rt.take_titlebar_action(), Some(rune::TitlebarAction::Drag));
        rt.pointer_up(x, y);
        rt.frame(0.0);
        let (x, y) = rt.find("viewer-fullscreen").expect("fullscreen button");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        assert_eq!(rt.take_titlebar_action(), None, "controls keep their press");
        rt.pointer_up(x, y);

        // A docked inspector is the rightmost pane: its controls clear the caption buttons
        // (horizontally or cleanly below the 42 pt titlebar) and the bar stops short of it.
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_inspector_open = true;
        let rt = with_insets(state);
        let next = element(&rt, "inspector-next").rect;
        assert!(
            next[0] + next[2] <= window_w - CAPTION + 0.5 || next[1] >= TOP_BAR_HEIGHT - 0.5,
            "inspector-next {next:?} clears caption buttons"
        );
        let bar = element(&rt, "viewer-top-bar").rect;
        assert!(bar[0] + bar[2] <= window_w - crate::inspector::PANEL_WIDTH + 0.5);
    }

    #[test]
    fn viewer_chrome_overlays_a_fixed_stage_and_clears_playback_controls() {
        for (w, h) in [(1440.0, 900.0), (1024.0, 720.0)] {
            for (kind, zoom) in [
                (MediaKind::Video, 1.0),
                (MediaKind::Image, 1.0),
                (MediaKind::Image, 2.0),
            ] {
                for inspector in [false, true] {
                    let mut state = viewer_state(kind);
                    state.viewer_inspector_open = inspector;
                    state.viewer_zoom = zoom;
                    let mut rt = Runtime::new(state, view, (w, h), Env::new(true, 1.0));
                    rt.frame(0.0);
                    let bounds = rt.presented("viewer-media-stage").unwrap().0;
                    let media = rt.presented("viewer-media").unwrap().0;
                    let film = rt.presented("viewer-filmstrip").unwrap().0;
                    let width = w - if inspector {
                        rt.state.inspector_width
                    } else {
                        0.0
                    };
                    assert_eq!(bounds, [0.0, 0.0, width, h]);
                    assert_eq!(film, [0.0, h - FILMSTRIP_HEIGHT, width, FILMSTRIP_HEIGHT]);
                    if kind == MediaKind::Video {
                        let dock = rt.presented("viewer-transport-capsule").unwrap().0;
                        assert!(dock[1] + dock[3] <= film[1], "dock {dock:?} film {film:?}");
                    }
                    for hidden in [true, false] {
                        rt.update(|s, _| s.viewer_chrome_hidden = hidden);
                        rt.frame(0.0);
                        rt.frame(0.2);
                        assert_eq!(rt.presented("viewer-media-stage").unwrap().0, bounds);
                        assert_eq!(rt.presented("viewer-media").unwrap().0, media);
                        assert_eq!(rt.presented("viewer-filmstrip").is_none(), hidden);
                    }
                }
            }
        }
    }

    #[test]
    fn space_toggles_video_even_with_a_focused_transport_button() {
        reset_playback_sessions();
        let size = (1440.0, 900.0);
        let spec = rune::AppSpec {
            on_key: Some(crate::on_key),
            ..rune::AppSpec::new("Viewer", size, video_state, view)
        };
        let mut rt = rune::App::new(spec)
            .on_key_capture(capture_player_space)
            .headless_runtime(size, Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "viewer-mute");
        assert_eq!(rt.presented_focus_key(), Some("viewer-mute"));
        let muted = rt.state.prefs.video_muted;
        for playing in [true, false] {
            rt.key(text_key(" "));
            rt.frame(0.0);
            rt.repeat_key(text_key(" "));
            rt.frame(0.0);
            assert_eq!(
                transport_for(&rt.state, active_summary(&rt.state).unwrap()).playing,
                playing
            );
            assert_eq!(rt.state.prefs.video_muted, muted);
            assert!(rt.state.viewer_open);
        }
    }

    #[test]
    fn space_also_works_after_clicking_a_docked_or_detached_control() {
        for popout in [false, true] {
            reset_playback_sessions();
            let size = (1440.0, 900.0);
            let spec = rune::AppSpec {
                on_key: Some(if popout {
                    detached_viewer_on_key
                } else {
                    crate::on_key
                }),
                ..rune::AppSpec::new(
                    "Player",
                    size,
                    video_state,
                    if popout { detached } else { docked },
                )
            };
            let capture = if popout {
                detached_player_space
            } else {
                capture_player_space
            };
            let mut rt = rune::App::new(spec)
                .on_key_capture(capture)
                .headless_runtime(size, Env::new(true, 1.0));
            rt.state.viewer_open = false;
            rt.state.viewer_detached = popout;
            rt.state.viewer_pane_open = !popout;
            rt.frame(0.0);
            click(&mut rt, "viewer-mute");
            rt.key(text_key(" "));
            rt.frame(0.0);
            assert!(!rt.state.viewer_open);
            assert!(transport_for(&rt.state, active_summary(&rt.state).unwrap()).playing);
        }
    }

    #[test]
    fn images_have_no_transport_and_empty_viewers_still_render() {
        let rt = runtime(viewer_state(MediaKind::Image));
        assert!(rt.presented("viewer-transport").is_none());
        assert!(rt.presented("viewer-filmstrip").is_some());

        let mut empty = DesktopState {
            viewer_open: true,
            ..DesktopState::default()
        };
        empty.selected_item = Some(ItemId(7));
        let rt = runtime(empty);
        assert!(rt.presented("viewer").is_some());
        assert!(rt.presented("viewer-empty").is_some());
        assert!(rt.presented("viewer-transport").is_none());
    }

    #[test]
    fn close_button_closes_the_viewer() {
        let mut rt = runtime(video_state());
        assert!(rt.state.viewer_open);

        click(&mut rt, "viewer-close");
        assert!(!rt.state.viewer_open);
        assert_eq!(rt.state.selected_item, Some(ItemId(4)), "selection is kept");
    }

    #[test]
    fn close_button_also_leaves_native_fullscreen() {
        let mut state = video_state();
        state.viewer_fullscreen = true;
        let mut rt = runtime(state);
        rt.set_full_screen(true);
        settle(&mut rt);

        click(&mut rt, "viewer-close");
        assert!(!rt.state.viewer_open);
        assert!(
            !rt.state.viewer_fullscreen,
            "closing the viewer releases the fullscreen window"
        );
    }

    #[test]
    fn detached_video_uses_ratings_and_escape_dismisses_the_shortcut_sheet_first() {
        let mut state = video_state();
        state.viewer_open = false;
        state.viewer_detached = true;
        state.select_single(ItemId(4));
        let mut rt = Runtime::new(state, detached, (1440.0, 900.0), Env::new(true, 1.0));
        rt.on_key = Some(detached_viewer_on_key);
        rt.frame(0.0);
        rt.key(text_key("4"));
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 4);
        rt.key(text_key("?"));
        rt.frame(0.0);
        assert!(rt.presented("dialog-panel").is_some());
        rt.key(text_key("0"));
        rt.frame(0.0);
        assert_eq!(rt.state.selected_item_detail.as_ref().unwrap().rating, 4);
        rt.key(key(rune::Key::Escape));
        rt.frame(0.0);
        assert!(rt.state.dialog.is_none() && rt.state.viewer_detached);
    }

    #[test]
    fn detached_video_fullscreen_targets_its_window_with_both_viewers_open() {
        for control in [
            "viewer-video-fullscreen",
            "viewer-video-hit",
            "viewer-fullscreen",
            "key",
        ] {
            reset_playback_sessions();
            let mut state = video_state();
            state.viewer_detached = true;
            let mut rt = Runtime::new(state, detached, (1440.0, 900.0), Env::new(true, 1.0));
            rt.on_key = Some(detached_viewer_on_key);
            rt.frame(0.0);
            assert_eq!(
                element(&rt, "viewer-video-fullscreen").label.as_deref(),
                Some("Enter fullscreen (F)")
            );
            match control {
                "viewer-video-hit" => {
                    click(&mut rt, control);
                    click(&mut rt, control);
                }
                "key" => {
                    rt.key(text_key("f"));
                }
                _ => click(&mut rt, control),
            }
            rt.frame(0.0);
            assert!(rt.state.detached_viewer_fullscreen, "{control}");
            assert!(
                !rt.state.viewer_fullscreen && !rt.state.viewer_chrome_hidden,
                "{control}"
            );
            rt.set_full_screen(true);
            rt.frame(0.0);
            assert_eq!(
                element(&rt, "viewer-video-fullscreen").label.as_deref(),
                Some("Exit fullscreen (F)")
            );
            rt.key(key(rune::Key::Escape));
            rt.frame(0.0);
            assert!(
                !rt.state.detached_viewer_fullscreen && rt.state.viewer_detached,
                "{control}"
            );
            assert!(rt.state.viewer_open && !rt.state.viewer_fullscreen);
        }
    }

    #[test]
    fn detached_video_ignores_main_fullscreen_when_rendering_and_closing() {
        let mut state = video_state();
        state.viewer_detached = true;
        state.viewer_fullscreen = true;
        let mut rt = Runtime::new(state, detached, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(
            element(&rt, "viewer-video-fullscreen").label.as_deref(),
            Some("Enter fullscreen (F)")
        );
        click(&mut rt, "viewer-close");
        assert!(rt.state.viewer_open && rt.state.viewer_fullscreen);
        assert!(!rt.state.viewer_detached && !rt.state.detached_viewer_fullscreen);
    }

    #[test]
    fn main_and_docked_video_ignore_the_detached_window_fullscreen_state() {
        for pane in [false, true] {
            let mut state = video_state();
            state.viewer_detached = true;
            state.detached_viewer_fullscreen = true;
            state.viewer_pane_open = pane;
            state.viewer_open = !pane;
            let render = if pane { docked } else { view };
            let mut rt = Runtime::new(state, render, (1440.0, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            click(&mut rt, "viewer-video-fullscreen");
            assert!(rt.state.viewer_open && rt.state.detached_viewer_fullscreen);
            assert_eq!(rt.state.viewer_fullscreen, !pane);
        }
    }

    #[test]
    fn fullscreen_button_toggles_the_window_and_swaps_its_glyph() {
        let mut rt = runtime(video_state());
        assert!(!rt.state.viewer_fullscreen);
        assert_eq!(
            element(&rt, "viewer-fullscreen").label.as_deref(),
            Some("Fullscreen")
        );

        click(&mut rt, "viewer-fullscreen");
        assert!(
            rt.state.viewer_fullscreen,
            "the press asks the window to go full screen"
        );

        // The window confirms the change (macOS at the Space transition, Windows and Linux on
        // the resize); the chrome follows the window, never the request.
        rt.set_full_screen(true);
        settle(&mut rt);
        assert_eq!(
            element(&rt, "viewer-fullscreen").label.as_deref(),
            Some("Exit Fullscreen"),
            "the engaged button offers the way out"
        );
        assert_eq!(
            element(&rt, "viewer-fullscreen").fill,
            PhoenixTheme::for_mode(rt.state.dark).accent.alpha(0.18),
            "the engaged fullscreen toggle reads as a tinted control"
        );

        click(&mut rt, "viewer-fullscreen");
        assert!(!rt.state.viewer_fullscreen);
        rt.set_full_screen(false);
        settle(&mut rt);
        assert_eq!(
            element(&rt, "viewer-fullscreen").label.as_deref(),
            Some("Fullscreen")
        );
    }

    #[test]
    fn the_fullscreen_button_follows_a_window_the_os_left_full_screen() {
        let mut rt = runtime(video_state());
        rt.set_full_screen(true);
        settle(&mut rt);
        assert_eq!(
            element(&rt, "viewer-fullscreen").label.as_deref(),
            Some("Exit Fullscreen")
        );

        // The person leaves full screen with the OS's own control; no viewer handler runs.
        rt.set_full_screen(false);
        settle(&mut rt);
        assert_eq!(
            element(&rt, "viewer-fullscreen").label.as_deref(),
            Some("Fullscreen"),
            "the button reports the window, not a stale request"
        );

        click(&mut rt, "viewer-fullscreen");
        assert!(
            rt.state.viewer_fullscreen,
            "the press does what the button reads, not a no-op"
        );
    }

    /// A single-item window whose active item is `kind` with extension `ext`.
    fn file_state(kind: MediaKind, ext: &str, path: &std::path::Path) -> DesktopState {
        let mut state = DesktopState {
            viewer_open: true,
            ..DesktopState::default()
        };
        let mut item = summary(4, kind, (kind == MediaKind::Video).then_some(150_000));
        item.ext = ext.to_string();
        item.name = "holiday".to_string();
        state.set_window_items(vec![item]);
        state.selected_item = Some(ItemId(4));
        state
            .item_media_paths
            .insert(ItemId(4), (path.to_path_buf(), 0));
        state
    }

    #[test]
    fn videos_show_a_file_card_with_open_in_default_player_and_reveal() {
        let path = std::env::temp_dir().join(format!("suzaku-video-{}.mp4", std::process::id()));
        std::fs::write(&path, b"not really a video").expect("temp file");
        let mut rt = runtime(file_state(MediaKind::Video, "mp4", &path));

        // Videos now play directly on the full GPU stage (never a static file card!).
        for key in [
            "viewer-video-stage",
            "viewer-media",
            "viewer-transport-capsule",
            "viewer-play",
        ] {
            assert!(rt.presented(key).is_some(), "{key} is presented");
        }

        click(&mut rt, "viewer-open-external");
        let requests = rt.take_path_requests();
        assert_eq!(requests.len(), 1, "one open request");
        assert_eq!(requests[0].path, path);
        assert_eq!(requests[0].action, rune::PathAction::Open);

        click(&mut rt, "viewer-reveal");
        let requests = rt.take_path_requests();
        assert_eq!(requests.len(), 1, "one reveal request");
        assert_eq!(requests[0].action, rune::PathAction::Reveal);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn documents_and_audio_get_the_card_with_the_right_open_label() {
        let path = std::env::temp_dir().join(format!("suzaku-doc-{}.pdf", std::process::id()));
        std::fs::write(&path, b"%PDF-1.4").expect("temp file");

        let mut state = file_state(MediaKind::Other, "pdf", &path);
        state.patch_item(ItemId(4), |item| {
            item.width = 0;
            item.height = 0;
        });
        let rt = runtime(state);
        assert!(rt.presented("viewer-file-card").is_some());
        assert!(
            rt.presented("viewer-file-play-badge").is_none(),
            "only videos wear a play badge"
        );
        assert_eq!(
            element(&rt, "viewer-open-player").label.as_deref(),
            Some("Open in Default App")
        );
        assert_eq!(
            element(&rt, "viewer-file-details").text.as_deref(),
            Some("PDF · PDF Document · 1.0 MB"),
            "a document with no pixel size shows no dimensions"
        );
        let glyph = element(&rt, "viewer-monogram");
        assert!(
            glyph.rect[2] > 0.0,
            "a document without a thumbnail shows its format glyph"
        );

        let rt = runtime(file_state(MediaKind::Other, "mp3", &path));
        assert_eq!(
            element(&rt, "viewer-open-player").label.as_deref(),
            Some("Open in Default Player")
        );
        assert!(
            element(&rt, "viewer-file-details")
                .text
                .as_deref()
                .is_some_and(|text| text.starts_with("MP3 · Audio")),
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn photos_keep_the_zoomable_stage_without_a_file_card() {
        let rt = runtime(viewer_state(MediaKind::Image));
        assert!(rt.presented("viewer-media").is_some());
        assert!(rt.presented("viewer-file-card").is_none());
        assert!(rt.presented("viewer-open-player").is_none());
    }

    #[test]
    fn the_zoom_group_keeps_its_width_whatever_the_readout_says() {
        let mut widths = Vec::new();
        let mut lefts = Vec::new();
        for zoom in [1.0, 2.5, 8.0, 0.3] {
            let mut state = viewer_state(MediaKind::Image);
            state.viewer_zoom = zoom;
            let rt = runtime(state);
            widths.push(element(&rt, "viewer-zoom-level").rect[2]);
            lefts.push(element(&rt, "viewer-zoom-group").rect[0]);
            let level = element(&rt, "viewer-zoom-level");
            let label = element(&rt, "viewer-zoom-level-text");
            assert!(
                label.rect[2] <= level.rect[2] - 4.0,
                "the number fits its box at zoom {zoom}"
            );
            assert!(
                ((label.rect[0] + label.rect[2] / 2.0) - (level.rect[0] + level.rect[2] / 2.0))
                    .abs()
                    < 1.0,
                "and sits centred in it"
            );
        }
        assert!(
            widths.windows(2).all(|w| (w[0] - w[1]).abs() < 0.01),
            "{widths:?}"
        );
        assert!(
            lefts.windows(2).all(|w| (w[0] - w[1]).abs() < 0.01),
            "the toolbar does not shift: {lefts:?}"
        );
    }

    #[test]
    fn zoom_group_offers_a_100_percent_shortcut() {
        let rt = runtime(viewer_state(MediaKind::Image));
        let actual = element(&rt, "viewer-zoom-actual");
        assert_eq!(
            actual.label.as_deref(),
            Some("Actual size (1 image pixel = 1 screen pixel)")
        );
        let caption = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.text.as_deref() == Some("1:1") && e.path.starts_with(&format!("{}/", actual.path))
            })
            .expect("the shortcut is captioned 1:1");
        assert!(caption.rect[2] > 0.0);
        // At Fit, `Fit` is the highlighted shortcut.
        assert!(element(&rt, "viewer-zoom-fit").fill.a > 0.0);
    }

    const IMAGE_TOOL_BUTTONS: [&str; 6] = [
        "viewer-transform",
        "viewer-loupe-toggle",
        "viewer-zoom-out",
        "viewer-zoom-actual",
        "viewer-zoom-fit",
        "viewer-zoom-in",
    ];

    #[test]
    fn image_tools_hide_on_videos_and_file_cards() {
        for kind in [MediaKind::Image, MediaKind::AnimatedImage] {
            let s = summary(1, kind, None);
            assert!(
                image_tools_apply(Some(&s)),
                "{kind:?} keeps the image tools"
            );
        }
        for kind in [MediaKind::Video, MediaKind::Other] {
            let s = summary(1, kind, None);
            assert!(
                !image_tools_apply(Some(&s)),
                "{kind:?} hides the image tools"
            );
        }
        let rt = runtime(video_state());
        for key in IMAGE_TOOL_BUTTONS {
            assert!(rt.presented(key).is_none(), "{key} hidden on a video");
        }
        let rt = runtime(viewer_state(MediaKind::Image));
        for key in IMAGE_TOOL_BUTTONS {
            assert!(rt.presented(key).is_some(), "{key} shown on a still");
        }
    }

    #[test]
    fn zoom_readout_reports_image_pixels_not_the_fit_factor() {
        // A 4000 px photo fitted to 1680 px: Fit is 42 % of its pixels; 1:1 reads 100 %.
        let actual = 4000.0 / 1680.0;
        assert_eq!(zoom_readout_percent(1.0, actual), 42);
        assert_eq!(zoom_readout_percent(actual, actual), 100);
        assert_eq!(zoom_readout_percent(1.0, 1.0), 100);
        assert_eq!(
            zoom_readout_percent(1.0, 0.0),
            100,
            "no pixels: neutral readout"
        );
    }

    #[test]
    fn filmstrip_tiles_follow_the_aspect_ratio_within_bounds() {
        let h = FILMSTRIP_THUMB_HEIGHT;
        assert_eq!(filmstrip_tile_width(1000, 1000), h.round());
        assert_eq!(
            filmstrip_tile_width(4000, 1000),
            (h * 1.8).round(),
            "panorama clamps"
        );
        assert_eq!(
            filmstrip_tile_width(100, 1000),
            (h * 0.6).round(),
            "sliver clamps"
        );
        assert_eq!(
            filmstrip_tile_width(0, 0),
            (h * 2.0 / 3.0).round(),
            "unknown is 2:3"
        );
        const { assert!(FILMSTRIP_NEIGHBOURS >= 25) };
    }

    #[test]
    fn filmstrip_scrolls_and_clicking_a_tile_prefetches_neighbours() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(
            rt.presented("filmstrip-11").is_some(),
            "the whole window renders"
        );
        click(&mut rt, "filmstrip-7");
        assert_eq!(rt.state.selected_item, Some(ItemId(7)));
    }

    #[test]
    fn the_current_filmstrip_tile_keeps_its_selection_ring_over_a_real_picture() {
        let dir = std::env::temp_dir().join(format!("suzaku-ring-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let pic = dir.join("pic.png");
        image::RgbaImage::from_pixel(30, 20, image::Rgba([200, 40, 40, 255]))
            .save(&pic)
            .expect("png");
        let mut state = viewer_state(MediaKind::Image);
        let active = state.selected_item.expect("an active item");
        for id in [active, ItemId(5)] {
            state.item_media_paths.insert(id, (pic.clone(), 0));
        }
        // The decoded tile (as the app has it once the picture is read).
        let _ = assets::load_tile(&pic);
        let theme = PhoenixTheme::for_mode(state.dark);
        let mut rt = runtime(state);
        settle(&mut rt);
        let tile = element(&rt, &format!("filmstrip-{}", active.0));
        let ring = element(&rt, &format!("filmstrip-ring-{}", active.0));
        for i in 0..4 {
            assert!(
                (tile.rect[i] - ring.rect[i]).abs() < 0.5,
                "the ring covers its tile: {:?} vs {:?}",
                tile.rect,
                ring.rect
            );
        }
        assert_eq!(
            ring.border_color,
            Some(theme.selection),
            "the active ring is selection-coloured"
        );
        let other = element(&rt, "filmstrip-ring-5");
        assert_ne!(
            other.border_color,
            Some(theme.selection),
            "other tiles carry no selection ring"
        );
        // The tile itself draws no border any more: that would be painted under the picture.
        assert!(
            tile.border_color.is_none_or(|c| c.a == 0.0),
            "the ring is a child over the picture, not a border under it: {:?}",
            tile.border_color
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fullscreen_video_controls_fade_after_idle_and_wake_on_move() {
        // Visible chrome + paused: shown until hidden.
        assert!(video_overlay_visible(
            false, false, false, false, 100.0, 0.0
        ));
        // Visible chrome + playing: hides on timeout or when not hovering, reveals on pointer move!
        assert!(!video_overlay_visible(false, false, false, true, 10.0, 8.0));
        assert!(video_overlay_visible(false, true, false, true, 10.0, 8.0));
        assert!(!video_overlay_visible(false, true, false, true, 10.6, 8.0));
        assert!(!video_overlay_visible(false, false, true, true, 100.0, 0.0));
        // Hidden chrome: fades 2.5 s after the last pointer move whether playing or paused,
        // windowed or fullscreen, and wakes immediately on pointer move.
        assert!(video_overlay_visible(true, true, true, true, 10.0, 8.0));
        assert!(!video_overlay_visible(true, true, true, true, 10.6, 8.0));
        assert!(video_overlay_visible(true, true, true, false, 10.0, 8.0));
        assert!(!video_overlay_visible(true, true, true, false, 10.6, 8.0));
        assert!(video_overlay_visible(true, true, false, false, 10.0, 8.0));
        assert!(!video_overlay_visible(true, true, false, false, 10.6, 8.0));
        assert!(!video_overlay_visible(true, false, false, true, 10.0, 8.0));

        let mut s = DesktopState {
            last_viewer_pointer_move_s: 8.0,
            ..DesktopState::default()
        };
        assert!(!note_viewer_clock(&mut s, 9.0));
        assert!(
            note_viewer_clock(&mut s, 10.6),
            "the fade frame is requested once"
        );
        assert!(!note_viewer_clock(&mut s, 11.0));
        assert_eq!(s.viewer_clock_s, 11.0);
    }

    #[test]
    fn unpausing_video_hides_overlay_immediately_and_mouse_move_reveals_with_timeout() {
        reset_playback_sessions();
        player_ui::reset();
        let mut rt = runtime(long_clip_state(1920, 1080));
        rt.state.viewer_clock_s = 10.0;
        rt.state.last_viewer_pointer_move_s = 10.0;
        rt.state.viewer_video_hovering = true;
        rt.frame(0.0);
        // Paused with chrome visible: full overlay (transport dock, top bar, filmstrip, arrows) shows.
        for key in [
            "viewer-transport-capsule",
            "viewer-top-bar",
            "viewer-filmstrip",
            "viewer-prev",
            "viewer-next",
        ] {
            assert!(rt.presented(key).is_some(), "{key} must show while paused");
        }

        // Unpause -> ENTIRE overlay hides immediately even while hovering and windowed!
        toggle_active_video_playback(&mut rt.state);
        rt.invalidate();
        rt.frame(0.0);
        for key in [
            "viewer-transport-capsule",
            "viewer-top-bar",
            "viewer-filmstrip",
            "viewer-prev",
            "viewer-next",
        ] {
            assert!(
                rt.presented(key).is_none(),
                "{key} must hide immediately when unpaused"
            );
        }

        // Moving pointer reveals the entire overlay (including top bar, filmstrip, and dock).
        let stage = element(&rt, "viewer-video-stage").rect;
        rt.pointer_move(stage[0] + stage[2] * 0.5, stage[1] + stage[3] * 0.5);
        rt.frame(0.0);
        for key in [
            "viewer-transport-capsule",
            "viewer-top-bar",
            "viewer-filmstrip",
            "viewer-prev",
            "viewer-next",
        ] {
            assert!(
                rt.presented(key).is_some(),
                "{key} must reveal on pointer movement while playing"
            );
        }

        // Moving pointer onto the filmstrip keeps the overlay alive instead of dropping hover.
        let film = element(&rt, "viewer-filmstrip").rect;
        rt.state.viewer_clock_s = 11.5;
        rt.pointer_move(film[0] + film[2] * 0.5, film[1] + film[3] * 0.5);
        rt.frame(0.0);
        for key in [
            "viewer-transport-capsule",
            "viewer-top-bar",
            "viewer-filmstrip",
        ] {
            assert!(
                rt.presented(key).is_some(),
                "{key} must stay visible while moving pointer over the filmstrip"
            );
        }

        // Synthetic same-coordinate pointer move past VIDEO_IDLE_FADE_S hides ENTIRE overlay.
        rt.state.viewer_clock_s = 14.5;
        rt.pointer_move(film[0] + film[2] * 0.5, film[1] + film[3] * 0.5);
        rt.frame(0.0);
        for key in [
            "viewer-transport-capsule",
            "viewer-top-bar",
            "viewer-filmstrip",
            "viewer-prev",
            "viewer-next",
        ] {
            assert!(
                rt.presented(key).is_none(),
                "{key} must hide after timeout even if synthetic same-pos move fires"
            );
        }

        // Pausing restores the entire overlay when chrome is visible.
        toggle_active_video_playback(&mut rt.state);
        rt.invalidate();
        rt.frame(0.0);
        for key in [
            "viewer-transport-capsule",
            "viewer-top-bar",
            "viewer-filmstrip",
            "viewer-prev",
            "viewer-next",
        ] {
            assert!(rt.presented(key).is_some(), "{key} must return on pause");
        }
        reset_playback_sessions();
        player_ui::reset();
    }

    #[test]
    fn animated_gif_schedules_wake_interval_and_recognizes_image_kind_gif() {
        let mut gif_item = summary(88, MediaKind::Image, None);
        gif_item.ext = "gif".into();
        assert!(
            is_animated_image_item(&gif_item),
            "GIFs stored as MediaKind::Image must still animate"
        );
        let mut state = DesktopState {
            viewer_open: true,
            selected_item: Some(gif_item.id),
            viewer_clock_s: 5.0,
            ..DesktopState::default()
        };
        state.set_window_items(vec![gif_item.clone()]);
        let frames = Arc::new(vec![
            (Pixels::from_rgba(1, 1, vec![255, 0, 0, 255]), 100),
            (Pixels::from_rgba(1, 1, vec![0, 255, 0, 255]), 100),
        ]);
        ANIM_SESSION.with(|slot| {
            *slot.borrow_mut() = Some(AnimatedSession {
                item_id: gif_item.id,
                path: PathBuf::from("demo.gif"),
                edit: phoenix_core::ItemEdit::default(),
                load: AnimLoadState::Ready {
                    frames,
                    truncated: false,
                },
                frame_idx: 0,
                playing: true,
                last_step_s: 5.0,
                needs_paint: false,
            });
        });
        assert!(
            video_wake_interval(&state).is_some(),
            "playing animated GIF must schedule a poll wake interval"
        );
        assert!(
            tick_animated_session(5.15),
            "GIF must advance after frame delay"
        );
        let idx = ANIM_SESSION.with(|slot| slot.borrow().as_ref().unwrap().frame_idx);
        assert_eq!(idx, 1);

        // Single-frame GIF decode completion promoted during `video_wake_interval` must still
        // trigger a repaint in `tick_animated_session`.
        let single_path = PathBuf::from("single-frame-promote-test.gif");
        let edit = phoenix_core::ItemEdit::default();
        let single_frames = Arc::new(vec![(Pixels::from_rgba(1, 1, vec![0, 0, 255, 255]), 100)]);
        {
            let mut cache = anim_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.entries.push_back((
                (single_path.clone(), edit),
                AnimLoadState::Ready {
                    frames: single_frames,
                    truncated: false,
                },
            ));
        }
        ANIM_SESSION.with(|slot| {
            *slot.borrow_mut() = Some(AnimatedSession {
                item_id: gif_item.id,
                path: single_path.clone(),
                edit,
                load: AnimLoadState::Loading,
                frame_idx: 0,
                playing: true,
                last_step_s: 0.0,
                needs_paint: false,
            });
        });
        assert!(video_wake_interval(&state).is_none());
        assert!(
            tick_animated_session(6.0),
            "promoted single-frame GIF must still request a repaint"
        );
        assert!(!tick_animated_session(6.1));
        {
            let mut cache = anim_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.entries.retain(|(k, _)| k.0 != single_path);
        }
        ANIM_SESSION.with(|slot| *slot.borrow_mut() = None);
    }

    fn right_click(rt: &mut Runtime<DesktopState>, key: &str) {
        let (x, y) = rt.find(key).expect("visible target");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        assert!(rt.popup_menu().is_some(), "no context menu on {key}");
    }

    #[test]
    fn file_menu_works_on_photos_videos_and_viewer_windows() {
        for kind in [MediaKind::Image, MediaKind::Video] {
            for mode in 0..3 {
                let mut state = viewer_state(kind);
                state.viewer_open = mode == 0;
                state.viewer_pane_open = mode == 1;
                state.viewer_detached = mode == 2;
                state.multi_selection.extend([ItemId(2), ItemId(4)]);
                let view_fn = match mode {
                    0 => view,
                    1 => docked,
                    _ => detached,
                };
                let mut rt = Runtime::new(state, view_fn, (1440.0, 900.0), Env::new(true, 1.0));
                rt.frame(0.0);
                right_click(&mut rt, "viewer-media");
                let menu = rt.popup_menu().unwrap();
                for key in [
                    "default-app",
                    "open-with",
                    "reveal",
                    "copy-path",
                    "tag-add",
                    "trash",
                ] {
                    assert!(menu.find(key).is_some(), "missing {key}");
                }
                assert!(menu.find("open").is_none());
                rt.resolve_popup(None).expect("dismiss");
                assert_eq!(rt.state.multi_selection.len(), 2);
                assert_eq!(rt.state.selected_item, Some(ItemId(4)));
                assert!(!rt.state.viewer_chrome_hidden);
            }
        }
    }

    #[test]
    fn viewer_menu_targets_the_clicked_comparison_and_filmstrip_item() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_compare_item = Some(ItemId(6));
        let path =
            std::env::temp_dir().join(format!("suzaku 互 & test-{}.png", std::process::id()));
        std::fs::write(&path, b"image").unwrap();
        state.item_media_paths.insert(ItemId(6), (path.clone(), 0));
        let mut rt = runtime(state);
        for (target, action, expected) in [
            ("viewer-compare-media", "reveal", rune::PathAction::Reveal),
            ("filmstrip-6", "default-app", rune::PathAction::Open),
        ] {
            right_click(&mut rt, target);
            rt.resolve_popup(Some(action)).unwrap();
            rt.frame(0.0);
            let requests = rt.take_path_requests();
            assert_eq!(requests.len(), 1, "{target}");
            assert_eq!(requests[0].path, path);
            assert_eq!(requests[0].action, expected);
            assert_eq!(rt.state.selected_item, Some(ItemId(4)));
        }
        right_click(&mut rt, "viewer-compare-media");
        rt.resolve_popup(Some("trash")).unwrap();
        assert_eq!(rt.state.selected_item, Some(ItemId(4)));
        assert_eq!(rt.state.viewer_compare_item, None);
        assert!(!rt.state.store.contains(ItemId(6)));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn trash_from_viewer_is_undoable_and_steps_forward_then_back() {
        let mut state = viewer_state(MediaKind::Image);
        state.multi_selection.extend([ItemId(2), ItemId(4)]);
        let mut rt = runtime(state);
        right_click(&mut rt, "viewer-media");
        rt.resolve_popup(Some("trash")).unwrap();
        assert!(rt.state.viewer_open);
        assert!(rt.state.store.contains(ItemId(2)));
        assert!(!rt.state.store.contains(ItemId(4)));
        assert_eq!(rt.state.selected_item, Some(ItemId(5)));
        assert!(rt.state.undo.can_undo());
        rt.state.select_single(ItemId(11));
        rt.frame(0.0);
        right_click(&mut rt, "viewer-media");
        rt.resolve_popup(Some("trash")).unwrap();
        assert_eq!(rt.state.selected_item, Some(ItemId(10)));
    }

    #[test]
    fn removing_the_last_item_exits_fullscreen_and_trash_only_offers_restore() {
        for trash_view in [false, true] {
            let mut state = viewer_state(MediaKind::Image);
            state.set_window_items(vec![summary(4, MediaKind::Image, None)]);
            state.select_single(ItemId(4));
            state.viewer_fullscreen = true;
            state.trash_view = trash_view;
            let mut rt = runtime(state);
            right_click(&mut rt, "viewer-media");
            assert_eq!(
                rt.popup_menu().unwrap().find("trash").is_some(),
                !trash_view
            );
            let action = if trash_view { "restore" } else { "trash" };
            rt.resolve_popup(Some(action)).unwrap();
            assert!(!rt.state.any_viewer_open());
            assert!(!rt.state.viewer_fullscreen);
            assert_eq!(rt.state.selected_item, None);
            assert!(rt.state.undo.can_undo());
        }
    }

    #[test]
    fn reveal_and_open_hand_the_file_to_the_platform() {
        let path = std::env::temp_dir().join(format!("suzaku-viewer-{}.png", std::process::id()));
        std::fs::write(&path, b"not really a png").expect("temp file");
        let mut state = viewer_state(MediaKind::Image);
        state.item_media_paths.insert(ItemId(4), (path.clone(), 0));
        let mut rt = runtime(state);

        click(&mut rt, "viewer-reveal");
        let requests = rt.take_path_requests();
        assert_eq!(requests.len(), 1, "one reveal request");
        assert_eq!(requests[0].path, path);
        assert_eq!(requests[0].action, rune::PathAction::Reveal);

        click(&mut rt, "viewer-open-external");
        let requests = rt.take_path_requests();
        assert_eq!(requests.len(), 1, "one open request");
        assert_eq!(requests[0].path, path);
        assert_eq!(requests[0].action, rune::PathAction::Open);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn reveal_reports_a_file_that_left_the_disk() {
        let gone = std::env::temp_dir().join(format!("suzaku-gone-{}.png", std::process::id()));
        std::fs::write(&gone, b"x").expect("temp file");
        std::fs::remove_file(&gone).expect("remove temp file");
        let mut state = viewer_state(MediaKind::Image);
        state.item_media_paths.insert(ItemId(4), (gone, 0));
        let mut rt = runtime(state);

        click(&mut rt, "viewer-reveal");
        assert!(rt.take_path_requests().is_empty(), "nothing to reveal");
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("File is missing from disk")
        );
    }

    fn edit_of(rt: &Runtime<DesktopState>, id: u32) -> ItemEdit {
        rt.state.item_edit(ItemId(id))
    }

    #[test]
    fn rotate_and_flip_actions_transform_the_stage() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(edit_of(&rt, 4).is_identity());

        let portrait = element(&rt, "viewer-media").rect;
        assert!(
            portrait[2] / portrait[3] < 1.0,
            "the 2160 × 3840 stage starts portrait"
        );

        transform(&mut rt, "viewer-rotate");
        assert_eq!(edit_of(&rt, 4).turns, 1);
        let landscape = element(&rt, "viewer-media").rect;
        assert!(
            landscape[2] / landscape[3] > 1.0,
            "a quarter turn swaps the stage axes to landscape"
        );

        for expected in [2, 3, 0] {
            transform(&mut rt, "viewer-rotate");
            assert_eq!(edit_of(&rt, 4).turns, expected);
        }
        assert!(
            rt.state.item_edits.is_empty(),
            "a full turn is no edit, so nothing is stored"
        );

        transform(&mut rt, "viewer-flip");
        assert!(edit_of(&rt, 4).flip_h);
        dismiss_transform(&mut rt);
        assert_eq!(
            element(&rt, "viewer-transform").fill,
            PhoenixTheme::for_mode(rt.state.dark).accent.alpha(0.18),
            "the transform control marks the edited photo"
        );
        transform(&mut rt, "viewer-flip");
        assert!(!edit_of(&rt, 4).flip_h);
    }

    #[test]
    fn rotate_left_and_flip_vertical_buttons_edit_the_active_image() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-rotate-left");
        assert_eq!(edit_of(&rt, 4).turns, 3);
        transform(&mut rt, "viewer-rotate");
        assert!(edit_of(&rt, 4).is_identity(), "right undoes left");
        transform(&mut rt, "viewer-flip-v");
        let flipped = edit_of(&rt, 4);
        assert_eq!((flipped.turns, flipped.flip_h), (2, true));
    }

    #[test]
    fn an_edit_stays_with_its_item_and_does_not_leak_to_the_next_photo() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-rotate");
        transform(&mut rt, "viewer-flip");
        dismiss_transform(&mut rt);
        click(&mut rt, "viewer-zoom-in");
        assert_eq!(edit_of(&rt, 4).turns, 1);
        assert!(rt.state.viewer_zoom > zoom_fit());

        click(&mut rt, "viewer-next");
        assert_eq!(rt.state.selected_item, Some(ItemId(5)));
        assert!(
            edit_of(&rt, 5).is_identity(),
            "the next photo is not edited"
        );
        assert_eq!(rt.state.viewer_zoom, zoom_fit());
        let media = element(&rt, "viewer-media").rect;
        assert!(media[2] / media[3] < 1.0, "the next photo stays portrait");

        click(&mut rt, "viewer-prev");
        assert_eq!(rt.state.selected_item, Some(ItemId(4)));
        assert_eq!(
            edit_of(&rt, 4).turns,
            1,
            "coming back, the first photo is still rotated"
        );
        let media = element(&rt, "viewer-media").rect;
        assert!(media[2] / media[3] > 1.0);
    }

    #[test]
    fn edits_can_be_undone_and_redone() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-rotate");
        transform(&mut rt, "viewer-flip");
        assert!(rt.state.undo_last_edit());
        assert!(!edit_of(&rt, 4).flip_h);
        assert_eq!(edit_of(&rt, 4).turns, 1);
        assert!(rt.state.undo_last_edit());
        assert!(edit_of(&rt, 4).is_identity());
        assert!(rt.state.redo_last_edit());
        assert_eq!(edit_of(&rt, 4).turns, 1);
    }

    #[test]
    fn read_only_mode_refuses_edits() {
        let mut state = viewer_state(MediaKind::Image);
        state.prefs.read_only_mode = true;
        let mut rt = runtime(state);
        transform(&mut rt, "viewer-rotate");
        assert!(rt.state.item_edits.is_empty());
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Read-only"))
        );
        assert!(!rt.state.begin_crop(), "crop is refused too");
    }

    #[test]
    fn reset_edits_clears_everything_and_is_one_undo_step() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-rotate");
        transform(&mut rt, "viewer-flip");
        dismiss_transform(&mut rt);
        click(&mut rt, "viewer-edit-menu");
        assert!(rt.presented("edit-menu-reset").is_some());
        click(&mut rt, "edit-menu-reset");
        assert!(rt.state.item_edits.is_empty());
        assert!(rt.state.undo_last_edit());
        assert_eq!(edit_of(&rt, 4).turns, 1);
        assert!(edit_of(&rt, 4).flip_h);
    }

    #[test]
    fn the_tools_menu_offers_save_and_export_only_for_edited_stills() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        click(&mut rt, "viewer-edit-menu");
        assert!(rt.presented("edit-menu-pick-color").is_some());
        assert!(rt.presented("edit-menu-background").is_some());
        assert!(
            rt.presented("edit-menu-save-new").is_none()
                && rt.presented("edit-menu-export").is_none()
                && rt.presented("edit-menu-reset").is_none(),
            "an unedited image has nothing to save or reset"
        );
        // A fresh viewer on an item that already carries an edit.
        let mut state = viewer_state(MediaKind::Image);
        state.item_edits.insert(
            ItemId(4),
            ItemEdit {
                turns: 1,
                ..ItemEdit::default()
            },
        );
        let mut rt = runtime(state);
        click(&mut rt, "viewer-edit-menu");
        for key in ["edit-menu-save-new", "edit-menu-export", "edit-menu-reset"] {
            assert!(rt.presented(key).is_some(), "{key}");
        }
    }

    #[test]
    fn a_framed_demo_crop_hides_the_edit_tools() {
        let mut state = viewer_state(MediaKind::Image);
        state
            .item_media_paths
            .insert(ItemId(4), (std::path::PathBuf::from("/demo/pose-1.png"), 1));
        let rt = runtime(state);
        for key in [
            "viewer-transform",
            "viewer-rotate",
            "viewer-flip",
            "viewer-crop",
            "viewer-edit-menu",
        ] {
            assert!(
                rt.presented(key).is_none(),
                "{key} would do nothing on a pre-posed demo crop"
            );
        }
    }

    #[test]
    fn the_annotation_button_opens_the_info_pane() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        rt.state.viewer_inspector_open = false;
        rt.frame(0.0);
        click(&mut rt, "viewer-annotate");
        assert!(rt.state.viewer_inspector_open);
    }

    fn crop_key(rt: &mut Runtime<DesktopState>, k: rune::Key, mods: rune::Mods) -> KeyOutcome {
        let outcome = key_core(&mut rt.state, &rune::KeyEvent { key: k, mods });
        rt.frame(0.0);
        outcome
    }

    #[test]
    fn crop_opens_with_a_box_and_aspect_presets_and_cancels_without_changes() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-crop");
        let session = rt.state.active_crop().expect("crop is open");
        assert_eq!(session.bounds, (2160.0, 3840.0));
        for key in [
            "crop-overlay",
            "crop-box",
            "crop-nw",
            "crop-ne",
            "crop-sw",
            "crop-se",
            "crop-n",
            "crop-s",
            "crop-e",
            "crop-w",
            "crop-bar",
            "crop-size",
            "crop-apply",
            "crop-cancel",
            "crop-aspect-free",
            "crop-aspect-original",
            "crop-aspect-1x1",
            "crop-aspect-4x3",
            "crop-aspect-3x2",
            "crop-aspect-16x9",
            "crop-aspect-9x16",
        ] {
            assert!(rt.presented(key).is_some(), "{key} is presented");
        }
        assert_eq!(
            element(&rt, "crop-size").text.as_deref(),
            Some("2160 × 3840 px"),
            "the readout shows the live size in pixels"
        );
        // The bar is as wide as its preset chips (plus padding), not as a line of hint text: it
        // never sticks out past the picture it floats over.
        let bar = element(&rt, "crop-bar").rect;
        let chips = element(&rt, "crop-aspects").rect;
        assert!(
            bar[2] <= chips[2] + 24.0,
            "crop bar {} pt wide around {} pt of presets",
            bar[2],
            chips[2]
        );
        assert!(
            element(&rt, "crop-apply").rect[0] + element(&rt, "crop-apply").rect[2]
                <= bar[0] + bar[2],
            "Apply stays inside the bar"
        );
        click(&mut rt, "crop-cancel");
        assert!(rt.state.active_crop().is_none());
        assert!(rt.state.item_edits.is_empty(), "cancelling changes nothing");
        assert!(rt.presented("crop-overlay").is_none());
    }

    #[test]
    fn choosing_an_aspect_preset_fits_the_box_and_updates_the_readout() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-crop");
        click(&mut rt, "crop-aspect-1x1");
        let (w, h) = rt.state.active_crop().expect("crop").pixel_size();
        assert_eq!((w, h), (2160, 2160));
        assert_eq!(
            element(&rt, "crop-size").text.as_deref(),
            Some("2160 × 2160 px")
        );
        click(&mut rt, "crop-aspect-16x9");
        let (w, h) = rt.state.active_crop().expect("crop").pixel_size();
        assert!((w as f32 / h as f32 - 16.0 / 9.0).abs() < 0.01, "{w}x{h}");
        click(&mut rt, "crop-aspect-free");
        assert_eq!(
            rt.state.active_crop().expect("crop").aspect,
            AspectPreset::Free
        );
    }

    #[test]
    fn apply_stores_the_crop_and_reshapes_the_stage() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-crop");
        click(&mut rt, "crop-aspect-1x1");
        click(&mut rt, "crop-apply");
        assert!(rt.state.active_crop().is_none());
        let stored = edit_of(&rt, 4);
        let crop = stored.crop.expect("a crop is stored");
        assert_eq!(stored.output_size(2160, 3840), (2160, 2160));
        assert!(crop.w > 0 && crop.h > 0);
        let media = element(&rt, "viewer-media").rect;
        assert!(
            (media[2] / media[3] - 1.0).abs() < 0.02,
            "the stage is square now: {media:?}"
        );
        // The transform control reads as engaged, and one undo removes the crop.
        settle(&mut rt);
        assert_eq!(
            element(&rt, "viewer-transform").fill,
            PhoenixTheme::for_mode(rt.state.dark).accent.alpha(0.18)
        );
        assert!(rt.state.undo_last_edit());
        assert!(rt.state.item_edits.is_empty());
    }

    #[test]
    fn enter_applies_and_escape_cancels_the_crop() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(rt.state.begin_crop());
        rt.state.crop_set_aspect(AspectPreset::Square);
        assert_eq!(
            crop_key(&mut rt, rune::Key::Enter, rune::Mods::default()),
            KeyOutcome::Handled
        );
        assert!(rt.state.active_crop().is_none());
        assert!(edit_of(&rt, 4).crop.is_some());

        assert!(rt.state.begin_crop());
        assert_eq!(
            crop_key(&mut rt, rune::Key::Escape, rune::Mods::default()),
            KeyOutcome::Handled
        );
        assert!(rt.state.active_crop().is_none());
        assert!(rt.state.viewer_open, "Escape only left the crop");
        assert!(edit_of(&rt, 4).crop.is_some(), "the earlier crop is kept");
    }

    #[test]
    fn arrow_keys_nudge_and_ctrl_arrows_resize_the_crop_box() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(rt.state.begin_crop());
        rt.state.crop_set_aspect(AspectPreset::Square);
        let start = rt.state.active_crop().expect("crop").rect;
        let shift = rune::Mods {
            shift: true,
            ..rune::Mods::default()
        };
        crop_key(&mut rt, rune::Key::Down, rune::Mods::default());
        assert_eq!(rt.state.active_crop().expect("crop").rect.y, start.y + 1.0);
        crop_key(&mut rt, rune::Key::Down, shift);
        assert_eq!(rt.state.active_crop().expect("crop").rect.y, start.y + 11.0);
        let ctrl = rune::Mods {
            ctrl: true,
            ..rune::Mods::default()
        };
        crop_key(&mut rt, rune::Key::Left, ctrl);
        let rect = rt.state.active_crop().expect("crop").rect;
        assert!(rect.w < start.w, "ctrl+arrow resized the box");
        assert!((rect.w - rect.h).abs() < 0.01, "the locked ratio is kept");
    }

    #[test]
    fn keys_other_than_crop_keys_are_swallowed_while_cropping() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(rt.state.begin_crop());
        assert_eq!(
            key_core(&mut rt.state, &text_key("r")),
            KeyOutcome::Handled,
            "R must not rotate the picture under the box"
        );
        assert!(edit_of(&rt, 4).is_identity());
    }

    #[test]
    fn edit_shortcuts_drive_the_same_actions_as_the_buttons() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        let shift = rune::Mods {
            shift: true,
            ..rune::Mods::default()
        };
        assert_eq!(key_core(&mut rt.state, &text_key("r")), KeyOutcome::Handled);
        assert_eq!(edit_of(&rt, 4).turns, 1);
        assert_eq!(
            key_core(&mut rt.state, &key_with(rune::Key::Text("R".into()), shift)),
            KeyOutcome::Handled
        );
        assert!(edit_of(&rt, 4).is_identity());
        assert_eq!(key_core(&mut rt.state, &text_key("h")), KeyOutcome::Handled);
        assert!(edit_of(&rt, 4).flip_h);
        assert_eq!(
            key_core(&mut rt.state, &key_with(rune::Key::Text("H".into()), shift)),
            KeyOutcome::Handled
        );
        assert_eq!((edit_of(&rt, 4).turns, edit_of(&rt, 4).flip_h), (2, false));
        assert_eq!(
            key_core(&mut rt.state, &text_key("n")),
            KeyOutcome::Annotate
        );
        assert_eq!(key_core(&mut rt.state, &text_key("b")), KeyOutcome::Handled);
        assert_eq!(rt.state.viewer_edit.background, StageBackground::Gray);
        assert_eq!(key_core(&mut rt.state, &text_key("e")), KeyOutcome::Handled);
        assert!(rt.state.viewer_edit.eyedropper);
        assert_eq!(
            key_core(&mut rt.state, &key(rune::Key::Escape)),
            KeyOutcome::Handled,
            "Escape disarms the colour picker first"
        );
        assert!(!rt.state.viewer_edit.eyedropper);
        assert_eq!(key_core(&mut rt.state, &text_key("x")), KeyOutcome::Handled);
        assert!(rt.state.active_crop().is_some());
    }

    #[test]
    fn edit_keys_do_nothing_on_a_video() {
        let mut state = viewer_state(MediaKind::Video);
        state.selected_item = Some(ItemId(4));
        let mut rt = runtime(state);
        assert_eq!(key_core(&mut rt.state, &text_key("r")), KeyOutcome::Ignored);
        assert!(rt.state.item_edits.is_empty());
        assert!(rt.presented("viewer-crop").is_none());
        assert!(rt.presented("viewer-edit-menu").is_none());
    }

    /// A runtime with the crop already open on a small box, so the handles are clear of the
    /// image edge (the view is built from the state it starts with).
    fn cropping_runtime() -> (Runtime<DesktopState>, PxRect) {
        let mut state = viewer_state(MediaKind::Image);
        assert!(state.begin_crop());
        let rect = PxRect::new(540.0, 960.0, 1080.0, 1920.0);
        state.viewer_edit.crop.as_mut().expect("crop").rect = rect;
        (runtime(state), rect)
    }

    fn centre(rt: &Runtime<DesktopState>, key: &str) -> (f32, f32) {
        let r = element(rt, key).rect;
        (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0)
    }

    #[test]
    fn dragging_a_crop_corner_resizes_the_box() {
        let (mut rt, before) = cropping_runtime();
        let (x, y) = centre(&rt, "crop-se");
        rt.pointer_down(x, y);
        rt.pointer_move(x - 40.0, y - 40.0);
        rt.pointer_up(x - 40.0, y - 40.0);
        rt.frame(0.0);
        let after = rt.state.active_crop().expect("crop").rect;
        assert!(
            after.w < before.w && after.h < before.h,
            "{before:?} → {after:?}"
        );
        assert!(
            (after.x - before.x).abs() < 0.5,
            "the opposite corner stays put"
        );
        assert!((after.y - before.y).abs() < 0.5);
    }

    #[test]
    fn dragging_an_edge_handle_moves_only_that_edge() {
        let (mut rt, before) = cropping_runtime();
        let (x, y) = centre(&rt, "crop-e");
        rt.pointer_down(x, y);
        rt.pointer_move(x - 30.0, y + 25.0);
        rt.pointer_up(x - 30.0, y + 25.0);
        rt.frame(0.0);
        let after = rt.state.active_crop().expect("crop").rect;
        assert!(after.w < before.w, "{before:?} → {after:?}");
        assert!((after.h - before.h).abs() < 0.5 && (after.y - before.y).abs() < 0.5);
    }

    #[test]
    fn dragging_inside_the_box_moves_it_keeping_its_size() {
        let (mut rt, before) = cropping_runtime();
        let (x, y) = centre(&rt, "crop-box");
        rt.pointer_down(x, y);
        rt.pointer_move(x + 20.0, y + 10.0);
        rt.pointer_up(x + 20.0, y + 10.0);
        rt.frame(0.0);
        let moved = rt.state.active_crop().expect("crop").rect;
        assert!(moved.x > before.x && moved.y > before.y);
        assert_eq!((moved.w, moved.h), (before.w, before.h));
    }

    #[test]
    fn pressing_outside_the_box_draws_a_new_one() {
        let (mut rt, before) = cropping_runtime();
        let media = element(&rt, "viewer-media").rect;
        let (ox, oy) = (media[0] + 6.0, media[1] + 6.0);
        rt.pointer_down(ox, oy);
        rt.pointer_move(ox + 80.0, oy + 80.0);
        rt.pointer_up(ox + 80.0, oy + 80.0);
        rt.frame(0.0);
        let fresh = rt.state.active_crop().expect("crop").rect;
        assert!(fresh.x < before.x && fresh.y < before.y, "{fresh:?}");
        assert!(
            fresh.w > crop_geom::MIN_CROP_PX,
            "the new box grew with the drag"
        );
    }

    #[test]
    fn a_locked_aspect_survives_corner_dragging() {
        let (mut rt, _) = cropping_runtime();
        click(&mut rt, "crop-aspect-1x1");
        let (x, y) = centre(&rt, "crop-se");
        rt.pointer_down(x, y);
        rt.pointer_move(x - 30.0, y - 10.0);
        rt.pointer_up(x - 30.0, y - 10.0);
        rt.frame(0.0);
        let r = rt.state.active_crop().expect("crop").rect;
        assert!((r.w - r.h).abs() < 0.5, "still square: {r:?}");
    }

    #[test]
    fn the_stage_backgrounds_apply_without_losing_the_photo() {
        let path = sample_png("bg");
        for bg in [
            StageBackground::Dark,
            StageBackground::Gray,
            StageBackground::Light,
            StageBackground::Checker,
        ] {
            let mut state = viewer_state(MediaKind::Image);
            state.item_media_paths.insert(ItemId(4), (path.clone(), 0));
            state.viewer_edit.background = bg;
            let rt = runtime(state);
            assert!(rt.presented("viewer-media").is_some(), "{bg:?}");
            assert!(
                rt.presented("viewer-monogram").is_none(),
                "{bg:?} keeps the photo"
            );
            assert_eq!(
                rt.presented("viewer-photo-layer").is_some(),
                bg == StageBackground::Checker,
                "{bg:?}: only the checkerboard needs a separate photo layer"
            );
            assert_eq!(
                rt.presented("viewer-stage-checker").is_some(),
                bg == StageBackground::Checker,
                "{bg:?}: full-stage checkerboard renders only for Checker"
            );
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn background_switcher_updates_viewer_canvas_stage_checker_and_prefs() {
        use crate::prefs_ext::ViewerBackground;
        let path = sample_png("bg-switch");
        let mut state = viewer_state(MediaKind::Image);
        state.item_media_paths.insert(ItemId(4), (path.clone(), 0));
        let mut rt = runtime(state);

        assert_eq!(element(&rt, "viewer").fill.hex(), "#050508ff");
        assert!(rt.presented("viewer-stage-checker").is_none());

        // Open the tools popover and click the viewer background switcher through all four modes.
        click(&mut rt, "viewer-edit-menu");
        assert!(rt.presented("edit-menu-background").is_some());

        let expected = [
            (
                StageBackground::Gray,
                ViewerBackground::Gray,
                "#808080ff",
                false,
            ),
            (
                StageBackground::Light,
                ViewerBackground::Light,
                "#f4f4f6ff",
                false,
            ),
            (
                StageBackground::Checker,
                ViewerBackground::Checker,
                "#afafafff",
                true,
            ),
            (
                StageBackground::Dark,
                ViewerBackground::Dark,
                "#050508ff",
                false,
            ),
        ];
        for (stage_bg, pref_bg, canvas_hex, has_checker) in expected {
            click(&mut rt, "edit-menu-background");
            settle(&mut rt);
            assert_eq!(rt.state.viewer_edit.background, stage_bg);
            assert_eq!(rt.state.prefs.preview.background, pref_bg);
            assert_eq!(
                element(&rt, "viewer").fill.hex(),
                canvas_hex,
                "{stage_bg:?} must repaint the outer viewer canvas"
            );
            assert_eq!(
                shown(&rt, "viewer-stage-checker"),
                has_checker,
                "{stage_bg:?} checkerboard stage layer"
            );
            assert_eq!(
                shown(&rt, "viewer-photo-layer"),
                has_checker,
                "{stage_bg:?} checkerboard photo layer"
            );
        }

        // Settings → Preview → Viewer Background (including Black) also drives both the full viewer
        // and the docked viewer pane, and restores via `apply_loaded_prefs`.
        for (pref_bg, canvas_hex, has_checker) in [
            (ViewerBackground::Black, "#000000ff", false),
            (ViewerBackground::Gray, "#808080ff", false),
            (ViewerBackground::Light, "#f4f4f6ff", false),
            (ViewerBackground::Checker, "#afafafff", true),
        ] {
            let mut prefs = crate::state::DesktopPreferences::default();
            prefs.preview.background = pref_bg;
            let mut s = viewer_state(MediaKind::Image);
            s.item_media_paths.insert(ItemId(4), (path.clone(), 0));
            s.apply_loaded_prefs(prefs);
            assert_eq!(
                s.viewer_edit.background,
                StageBackground::from_viewer_bg(pref_bg)
            );
            let rt_full = runtime(s.clone());
            assert_eq!(element(&rt_full, "viewer").fill.hex(), canvas_hex);
            assert_eq!(
                rt_full.presented("viewer-stage-checker").is_some(),
                has_checker
            );

            let rt_pane = Runtime::new(
                s,
                |st, cx| {
                    let t = PhoenixTheme::from_state(st);
                    docked_viewer_view_with_width(st, &t, cx, 420.0)
                },
                (420.0, 760.0),
                Env::new(true, 1.0),
            );
            let mut rt_pane = rt_pane;
            rt_pane.frame(0.0);
            assert_eq!(element(&rt_pane, "viewer-pane").fill.hex(), canvas_hex);
            assert_eq!(
                rt_pane.presented("viewer-pane-checker").is_some(),
                has_checker
            );
        }

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn escape_exits_colour_picker_before_closing_detached_viewer() {
        let path = sample_png("detached-picker-esc");
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_open = false;
        state.viewer_detached = true;
        state.item_media_paths.insert(ItemId(4), (path.clone(), 0));
        let mut rt = Runtime::new(state, detached, (1440.0, 900.0), Env::new(true, 1.0));
        rt.on_key = Some(detached_viewer_on_key);
        rt.frame(0.0);

        click(&mut rt, "viewer-edit-menu");
        click(&mut rt, "edit-menu-pick-color");
        assert!(rt.state.viewer_edit.eyedropper);
        assert!(rt.presented("picker-chip").is_some());

        // First Escape exits ONLY the colour picker; detached viewer stays open.
        rt.key(key(rune::Key::Escape));
        rt.frame(0.0);
        assert!(
            !rt.state.viewer_edit.eyedropper,
            "Escape must exit the colour picker"
        );
        assert!(rt.presented("picker-chip").is_none());
        assert!(
            rt.state.viewer_detached,
            "Escape exiting the colour picker must not close the detached viewer"
        );

        // Second Escape closes the detached viewer.
        rt.key(key(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.viewer_detached);

        // If a tool menu is open over the colour picker, Escape closes the menu first, then the picker.
        rt.state.viewer_detached = true;
        rt.state.viewer_edit.eyedropper = true;
        rt.state.viewer_edit.menu = Some(edit::EditMenu::Tools);
        rt.frame(0.0);
        rt.key(key(rune::Key::Escape));
        rt.frame(0.0);
        assert!(rt.state.viewer_edit.menu.is_none());
        assert!(rt.state.viewer_edit.eyedropper);
        assert!(rt.state.viewer_detached);

        rt.key(key(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.viewer_edit.eyedropper);
        assert!(rt.state.viewer_detached);

        // Closing the detached viewer via close button, redock, or close_detached_viewer clears
        // eyedropper/menu even when the docked viewer pane is open (while lightbox is closed).
        for close_key in ["viewer-close", "viewer-redock"] {
            rt.state.viewer_open = false;
            rt.state.viewer_detached = true;
            rt.state.viewer_pane_open = true;
            rt.state.viewer_edit.eyedropper = true;
            rt.state.viewer_edit.menu = None;
            rt.frame(0.0);
            click(&mut rt, close_key);
            assert!(
                !rt.state.viewer_detached
                    && !rt.state.viewer_edit.eyedropper
                    && rt.state.viewer_edit.menu.is_none(),
                "{close_key} must clear detached eyedropper state"
            );
        }
        rt.state.viewer_open = false;
        rt.state.viewer_detached = true;
        rt.state.viewer_pane_open = true;
        rt.state.viewer_edit.eyedropper = true;
        rt.state.viewer_edit.menu = Some(edit::EditMenu::Tools);
        close_detached_viewer(&mut rt.state);
        assert!(
            !rt.state.viewer_detached
                && !rt.state.viewer_edit.eyedropper
                && rt.state.viewer_edit.menu.is_none(),
            "close_detached_viewer must clear detached eyedropper and menu state"
        );

        // Navigating to a video hides picker-chip so it does not intercept Escape.
        let mut video_st = viewer_state(MediaKind::Video);
        video_st.viewer_edit.eyedropper = true;
        let rt_video = runtime(video_st);
        assert!(
            !shown(&rt_video, "picker-chip"),
            "picker-chip must not mount on video items"
        );

        // Comment editing / drawing cancels before eyedropper on Escape, and arming eyedropper
        // clears active comment drawing.
        let mut comment_st = viewer_state(MediaKind::Image);
        comment_st
            .item_media_paths
            .insert(ItemId(4), (path.clone(), 0));
        comment_st.comments.drawing = true;
        comment_st.toggle_eyedropper();
        assert!(comment_st.viewer_edit.eyedropper && !comment_st.comments.drawing);
        comment_st.comments.editing = Some((ItemId(4), "c1".to_string()));
        let mut rt_comment = runtime(comment_st);
        rt_comment.key(key(rune::Key::Escape));
        rt_comment.frame(0.0);
        assert!(
            rt_comment.state.comments.editing.is_none(),
            "first Escape cancels comment editing before disarming eyedropper"
        );
        assert!(rt_comment.state.viewer_edit.eyedropper);
        rt_comment.key(key(rune::Key::Escape));
        rt_comment.frame(0.0);
        assert!(!rt_comment.state.viewer_edit.eyedropper);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_zoom_readout_opens_presets_that_set_the_zoom() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        click(&mut rt, "viewer-zoom-level");
        for key in [
            "zoom-preset-fit",
            "zoom-preset-25",
            "zoom-preset-50",
            "zoom-preset-100",
            "zoom-preset-200",
            "zoom-preset-400",
            "zoom-preset-800",
        ] {
            assert!(rt.presented(key).is_some(), "{key}");
        }
        click(&mut rt, "zoom-preset-400");
        assert!(rt.state.viewer_zoom > zoom_fit());
        assert!(
            rt.state.viewer_edit.menu.is_none(),
            "choosing closes the menu"
        );
    }

    #[test]
    fn the_colour_picker_samples_the_picture_and_copies_hex() {
        let path = sample_png("pick");
        let mut state = viewer_state(MediaKind::Image);
        state.item_media_paths.insert(ItemId(4), (path.clone(), 0));
        state.viewer_edit.eyedropper = true;
        let mut rt = runtime(state);
        assert!(rt.presented("picker-chip").is_some());
        let (x, y) = rt.find("viewer-media").expect("media");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        let picked = rt.state.viewer_edit.picked.expect("a colour was picked");
        assert_eq!(picked.item, ItemId(4));
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.starts_with("Copied #"))
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn crop_is_not_offered_while_comparing() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_compare_item = Some(ItemId(5));
        let rt = runtime(state);
        assert!(rt.presented("viewer-crop").is_none());
        let mut state = rt.state;
        assert!(!state.begin_crop());
    }

    #[test]
    fn favourite_and_slideshow_actions_toggle_their_state() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(!rt.state.store.get(4).unwrap().favourite);

        click(&mut rt, "viewer-fav");
        assert!(rt.state.store.get(4).unwrap().favourite);
        assert_eq!(
            element(&rt, "viewer-fav").label.as_deref(),
            Some("Remove from favorites")
        );

        click(&mut rt, "viewer-fav");
        assert!(!rt.state.store.get(4).unwrap().favourite);

        click(&mut rt, "viewer-slideshow");
        assert!(rt.state.viewer_slideshow);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Slideshow started")),
            "starting a slideshow confirms it in the status line"
        );
        click(&mut rt, "viewer-slideshow");
        assert!(!rt.state.viewer_slideshow);
    }

    #[test]
    fn zoom_actual_size_draws_the_photo_at_its_own_pixels() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        click(&mut rt, "viewer-zoom-in");
        click(&mut rt, "viewer-zoom-in");
        assert!(rt.state.viewer_zoom > 1.0);

        click(&mut rt, "viewer-zoom-actual");
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0), "actual size re-centres");
        // 2160 px across the width the portrait photo is fitted to at zoom 1.0.
        let stage = stage_bounds((1440.0, 900.0), 0.0);
        let fitted = stage.1 * (2160.0 / 3840.0);
        let expected = 2160.0 / fitted;
        assert!(
            (rt.state.viewer_zoom - expected).abs() < 0.01,
            "1:1 is {} (one pixel per point), got {}",
            expected,
            rt.state.viewer_zoom
        );
        assert_ne!(
            rt.state.viewer_zoom,
            zoom_fit(),
            "1:1 must not be the same thing as Fit"
        );

        click(&mut rt, "viewer-zoom-fit");
        assert_eq!(rt.state.viewer_zoom, zoom_fit());
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));
    }

    #[test]
    fn actual_size_after_a_quarter_turn_measures_the_rotated_axis() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        transform(&mut rt, "viewer-rotate");
        assert_eq!(edit_of(&rt, 4).turns, 1);

        dismiss_transform(&mut rt);
        click(&mut rt, "viewer-zoom-actual");
        // Turned 90°, the fitted width holds the photo's 3840 px height.
        let stage = stage_bounds((1440.0, 900.0), 0.0);
        let turned = 3840.0 / 2160.0;
        let fitted = if stage.0 / stage.1 >= turned {
            stage.1 * turned
        } else {
            stage.0
        };
        let expected = 3840.0 / fitted;
        assert!(
            (rt.state.viewer_zoom - expected).abs() < 0.01,
            "a turned photo's 1:1 is {expected}, got {}",
            rt.state.viewer_zoom
        );
    }

    #[test]
    fn actual_size_measures_device_pixels_on_a_scaled_display() {
        reset_playback_sessions();
        let mut rt = Runtime::new(
            viewer_state(MediaKind::Image),
            view,
            (1440.0, 900.0),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        click(&mut rt, "viewer-zoom-actual");

        let stage = stage_bounds((1440.0, 900.0), 0.0);
        let fitted = stage.1 * (2160.0 / 3840.0);
        let expected = 2160.0 / (fitted * 2.0);
        assert!(
            (rt.state.viewer_zoom - expected).abs() < 0.01,
            "on a 2x display one image pixel is half a point: {expected}, got {}",
            rt.state.viewer_zoom
        );

        // A host that reports a broken scale must not blank or explode the zoom.
        for bad in [0.0, -2.0, f32::NAN, f32::INFINITY] {
            let mut broken = Runtime::new(
                viewer_state(MediaKind::Image),
                view,
                (1440.0, 900.0),
                Env::new(true, bad),
            );
            broken.frame(0.0);
            click(&mut broken, "viewer-zoom-actual");
            let zoom = broken.state.viewer_zoom;
            assert!(
                zoom.is_finite() && (VIEWER_MIN_ZOOM..=VIEWER_MAX_ZOOM).contains(&zoom),
                "scale {bad} still lands on a usable zoom, got {zoom}"
            );
            assert_eq!(broken.state.viewer_pan, (0.0, 0.0));
        }
    }

    #[test]
    fn zoom_buttons_update_zoom_and_clamp_the_pan() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        let stage = stage_bounds((1440.0, 900.0), 0.0);

        click(&mut rt, "viewer-zoom-in");
        assert!((rt.state.viewer_zoom - VIEWER_ZOOM_STEP).abs() < 1e-6);
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));

        click(&mut rt, "viewer-zoom-out");
        assert_eq!(rt.state.viewer_zoom, 1.0);

        rt.state.viewer_pan = (9_000.0, 9_000.0);
        rt.state.viewer_zoom = 4.0;
        click(&mut rt, "viewer-zoom-out");
        let expected = clamp_pan((9_000.0, 9_000.0), rt.state.viewer_zoom, stage);
        assert_eq!(rt.state.viewer_pan, expected);
        assert!(
            rt.state.viewer_pan != (9_000.0, 9_000.0),
            "zooming out re-clamps an oversized pan"
        );

        click(&mut rt, "viewer-zoom-fit");
        assert_eq!(rt.state.viewer_zoom, 1.0);
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));
    }

    #[test]
    fn disabled_viewer_arrows_preserve_the_current_photo_and_zoom() {
        for (id, arrow) in [(0, "viewer-prev"), (11, "viewer-next")] {
            let mut state = viewer_state(MediaKind::Image);
            state.selected_item = Some(ItemId(id));
            state.viewer_zoom = 3.0;
            state.viewer_pan = (0.0, 15.0);
            let mut rt = runtime(state);
            click(&mut rt, arrow);
            settle(&mut rt);
            assert_eq!(rt.state.selected_item, Some(ItemId(id)));
            assert_eq!(rt.state.viewer_zoom, 3.0, "{arrow} reset the zoom");
            assert_eq!(rt.state.viewer_pan, (0.0, 15.0));
            assert!(
                !rt.state.viewer_chrome_hidden,
                "{arrow} passed the click to the stage"
            );
        }
    }

    #[test]
    fn navigating_past_an_edge_keeps_zoom_for_keys_and_wheel() {
        for (id, outward, inward, delta) in [
            (0, rune::Key::Left, rune::Key::Right, 1.0),
            (11, rune::Key::Right, rune::Key::Left, -1.0),
        ] {
            let mut state = viewer_state(MediaKind::Image);
            state.selected_item = Some(ItemId(id));
            state.prefs.viewer_wheel_mode = ViewerWheelMode::Navigate;
            state.viewer_zoom = 2.0;
            state.viewer_pan = (0.0, 25.0);
            let mut rt = runtime(state);
            rt.on_key = Some(crate::on_key);
            rt.key(key(outward));
            rt.frame(0.0);
            assert_eq!(rt.state.viewer_zoom, 2.0, "edge key reset zoom");
            rt.wheel_event(WheelEvent::new(0.0, delta).at(720.0, 450.0));
            rt.frame(0.0);
            assert_eq!(rt.state.selected_item, Some(ItemId(id)));
            assert_eq!(rt.state.viewer_zoom, 2.0, "edge scroll reset zoom");
            assert_eq!(rt.state.viewer_pan, (0.0, 25.0));
            rt.key(key(inward));
            rt.frame(0.0);
            assert_ne!(rt.state.selected_item, Some(ItemId(id)));
            assert_eq!(rt.state.viewer_zoom, zoom_fit());
            assert_eq!(rt.state.viewer_pan, (0.0, 0.0));
            rt.wheel_event(WheelEvent::new(0.0, delta).at(720.0, 450.0));
            rt.frame(0.0);
            assert_eq!(rt.state.selected_item, Some(ItemId(id)));
        }
    }

    #[test]
    fn prev_next_step_through_the_window_and_fit_each_item() {
        let mut rt = runtime(video_state());
        rt.state.viewer_zoom = 2.0;
        rt.state.viewer_pan = (10.0, 10.0);

        click(&mut rt, "viewer-next");
        assert_eq!(rt.state.selected_item, Some(ItemId(5)));
        assert_eq!(rt.state.viewer_zoom, 1.0, "a new item starts fitted");
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));

        click(&mut rt, "viewer-prev");
        click(&mut rt, "viewer-prev");
        assert_eq!(rt.state.selected_item, Some(ItemId(3)));

        for _ in 0..20 {
            click(&mut rt, "viewer-prev");
        }
        assert_eq!(
            rt.state.selected_item,
            Some(ItemId(0)),
            "clamped at the start"
        );

        for _ in 0..40 {
            click(&mut rt, "viewer-next");
        }
        assert_eq!(
            rt.state.selected_item,
            Some(ItemId(11)),
            "clamped at the end"
        );
    }

    #[test]
    fn filmstrip_click_selects_the_item_and_refits() {
        let mut rt = runtime(video_state());
        rt.state.viewer_zoom = 2.0;
        rt.state.viewer_pan = (8.0, 8.0);

        click(&mut rt, "filmstrip-9");
        assert_eq!(rt.state.selected_item, Some(ItemId(9)));
        assert_eq!(rt.state.viewer_zoom, 1.0);
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));
        assert!(
            rt.state.viewer_open,
            "the filmstrip stays inside the viewer"
        );
    }

    #[test]
    fn transport_toggles_and_scrubs_the_session() {
        let mut rt = runtime(video_state());
        let item = summary(4, MediaKind::Video, Some(60_000));
        assert!(!playback_state_for(&item).playing);

        click(&mut rt, "viewer-play");
        assert!(playback_state_for(&item).playing);
        // Unpausing hides the overlay immediately; moving the pointer over the stage reveals it.
        assert!(rt.presented("viewer-play").is_none());
        let stage = element(&rt, "viewer-video-stage").rect;
        rt.pointer_move(stage[0] + stage[2] * 0.5, stage[1] + stage[3] * 0.5);
        rt.frame(0.0);
        assert_eq!(
            element(&rt, "viewer-play").label.as_deref(),
            Some("Pause (Space)")
        );

        click(&mut rt, "viewer-play");
        assert!(!playback_state_for(&item).playing);

        // Press a quarter of the way into the scrub track.
        let ([x, y, w, h], _) = rt.presented("viewer-progress").expect("track is drawn");
        rt.pointer_down(x + w * 0.25, y + h * 0.5);
        rt.pointer_up(x + w * 0.25, y + h * 0.5);
        rt.frame(0.0);
        let position = playback_state_for(&item).position_ms;
        assert!(
            (14_000..=16_000).contains(&position),
            "a quarter of 60s is 15s, got {position}ms"
        );

        // The filled part of the track still forwards presses to the seek control.
        let ([x, y, w, h], _) = rt.presented("viewer-progress").expect("track is drawn");
        rt.pointer_down(x + w * 0.75, y + h * 0.5);
        rt.pointer_up(x + w * 0.75, y + h * 0.5);
        rt.frame(0.0);
        let position = playback_state_for(&item).position_ms;
        assert!(
            (44_000..=46_000).contains(&position),
            "three quarters of 60s is 45s, got {position}ms"
        );
    }

    #[test]
    fn dragging_pans_media_only_while_zoomed() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        let (x, y) = rt.find("viewer-media").expect("media is presented");

        // At fit zoom the pan is pinned to the centre.
        rt.pointer_down(x, y);
        rt.pointer_move(x + 60.0, y + 30.0);
        rt.pointer_up(x + 60.0, y + 30.0);
        rt.frame(0.0);
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));

        rt.state.viewer_zoom = 4.0;
        rt.frame(0.0);
        let (x, y) = rt.find("viewer-media").expect("media is presented");
        rt.pointer_down(x, y);
        rt.pointer_move(x + 60.0, y + 30.0);
        rt.pointer_up(x + 60.0, y + 30.0);
        rt.frame(0.0);
        assert_eq!(rt.state.viewer_pan, (60.0, 30.0));
    }

    /// A tiny opaque PNG so a test can exercise the real-photo path without repository assets.
    fn sample_png(tag: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("suzaku-viewer-{}-{tag}.png", std::process::id()));
        let mut buffer = image::RgbaImage::new(12, 18);
        for (x, y, pixel) in buffer.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x * 20) as u8, (y * 12) as u8, 96, 255]);
        }
        buffer.save(&path).expect("write the sample png");
        path
    }

    #[test]
    fn a_framed_photo_replaces_the_placeholder_monogram() {
        let path = sample_png("stage");
        let mut state = viewer_state(MediaKind::Image);
        state.item_media_paths.insert(ItemId(4), (path.clone(), 0));
        let rt = runtime(state);

        assert!(rt.presented("viewer-media").is_some());
        assert!(
            rt.presented("viewer-monogram").is_none(),
            "a decoded photo needs no placeholder letter"
        );
        assert!(
            rt.presented("viewer-ext").is_none(),
            "the top bar already shows the format, so no badge clutters the photo"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_thumbnails_keep_the_placeholder_monogram() {
        let rt = runtime(viewer_state(MediaKind::Image));
        assert!(rt.presented("viewer-monogram").is_some());
    }

    #[test]
    fn a_rotated_photo_decodes_through_the_transform_path() {
        let path = sample_png("rotated");
        let mut state = viewer_state(MediaKind::Image);
        state.item_media_paths.insert(ItemId(4), (path.clone(), 0));
        state.item_edits.insert(
            ItemId(4),
            ItemEdit {
                turns: 1,
                flip_h: true,
                crop: None,
            },
        );
        let rt = runtime(state);

        assert!(
            rt.presented("viewer-monogram").is_none(),
            "the rotated and flipped original still decodes"
        );
        let media = element(&rt, "viewer-media").rect;
        assert!(
            media[2] / media[3] > 1.0,
            "the stage follows the rotated aspect"
        );

        let _ = std::fs::remove_file(path);
    }

    /// Lets the double-click window pass and runs the poll step that applies a lone click.
    fn wait_out_tap(rt: &mut Runtime<DesktopState>) {
        std::thread::sleep(std::time::Duration::from_secs_f64(
            crate::tap_debounce::TAP_WINDOW.as_secs_f64() + 0.05,
        ));
        assert!(tick_chrome_tap(&mut rt.state));
        rt.invalidate();
        settle(rt);
    }

    #[test]
    fn double_clicking_the_photo_zooms_without_toggling_the_chrome() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(!rt.state.viewer_chrome_hidden);
        click(&mut rt, "viewer-media");
        let (x, y) = rt.find("viewer-media").unwrap();
        rt.pointer_down(x, y);
        rt.frame(0.0);
        assert_eq!(
            rt.state.viewer_zoom, 2.0,
            "already zoomed before the second release"
        );
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.viewer_zoom, 2.0, "a double click zooms to 2×");
        std::thread::sleep(std::time::Duration::from_secs_f64(
            crate::tap_debounce::TAP_WINDOW.as_secs_f64() + 0.05,
        ));
        assert!(
            !tick_chrome_tap(&mut rt.state),
            "no single-click toggle is left waiting"
        );
        assert!(!rt.state.viewer_chrome_hidden, "the chrome did not toggle");
        // Zoom back out with another double click: still no chrome toggle.
        std::thread::sleep(std::time::Duration::from_millis(600));
        click(&mut rt, "viewer-media");
        click(&mut rt, "viewer-media");
        assert_eq!(rt.state.viewer_zoom, 1.0);
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));
        assert!(!rt.state.viewer_chrome_hidden);
    }

    #[test]
    fn double_clicking_off_center_zooms_into_the_clicked_location() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        let ([rx, ry, rw, rh], _) = rt.presented("viewer-media").unwrap();
        // Double-click near the bottom-right quadrant of the photo.
        let click_x = rx + rw * 0.75;
        let click_y = ry + rh * 0.75;
        rt.pointer_down(click_x, click_y);
        rt.pointer_up(click_x, click_y);
        rt.frame(0.0);
        rt.pointer_down(click_x, click_y);
        rt.frame(0.0);
        assert_eq!(rt.state.viewer_zoom, 2.0);
        assert!(
            rt.state.viewer_pan.0 < -10.0 && rt.state.viewer_pan.1 < -10.0,
            "clicking bottom-right shifts pan up-left so that point stays under the cursor: {:?}",
            rt.state.viewer_pan
        );
        // The clicked local offset `(u, v)` stays at the same screen coordinate after zooming:
        // `pan + 2 * (u, v) == 1 * (u, v)` -> `pan == -(u, v)` (within clamp).
        let u = rw * 0.25;
        let v = rh * 0.25;
        assert!((rt.state.viewer_pan.0 - (-u)).abs() < 1.5);
        assert!((rt.state.viewer_pan.1 - (-v)).abs() < 1.5);
        rt.pointer_up(click_x, click_y);
        rt.frame(0.0);

        // Second double-click zooms back out to fit and re-centres.
        std::thread::sleep(std::time::Duration::from_millis(600));
        rt.pointer_down(click_x, click_y);
        rt.pointer_up(click_x, click_y);
        rt.frame(0.0);
        rt.pointer_down(click_x, click_y);
        rt.pointer_up(click_x, click_y);
        rt.frame(0.0);
        assert_eq!(rt.state.viewer_zoom, 1.0);
        assert_eq!(rt.state.viewer_pan, (0.0, 0.0));
    }

    #[test]
    fn double_click_zoom_clamps_near_edges_and_handles_top_left() {
        let stage = (1000.0, 800.0);
        // Top-left quadrant shifts pan positive (down-right).
        let (z, pan) = double_click_zoom(1.0, (0.0, 0.0), (150.0, 100.0), (600.0, 600.0), stage);
        assert_eq!(z, 2.0);
        assert_eq!(pan, (150.0, 200.0));
        // Far corner clamps cleanly to `stage * (z - 1) / 2`.
        let (z, pan) = double_click_zoom(1.0, (0.0, 0.0), (0.0, 0.0), (1200.0, 1000.0), stage);
        assert_eq!(z, 2.0);
        assert_eq!(pan, (500.0, 400.0));
        // Already zoomed -> resets to fit.
        let (z, pan) = double_click_zoom(2.0, pan, (100.0, 100.0), (1200.0, 1000.0), stage);
        assert_eq!(z, 1.0);
        assert_eq!(pan, (0.0, 0.0));
    }

    #[test]
    fn a_click_still_waiting_when_the_viewer_closes_never_reaches_the_next_viewer() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        click(&mut rt, "viewer-media");
        assert!(rt.state.viewer_tap.is_waiting());
        rt.state.close_viewer();
        std::thread::sleep(std::time::Duration::from_secs_f64(
            crate::tap_debounce::TAP_WINDOW.as_secs_f64() + 0.05,
        ));
        assert!(!tick_chrome_tap(&mut rt.state));
        // Closed by a path that does not go through close_viewer: the poll still drops it.
        rt.state.viewer_open = true;
        click(&mut rt, "viewer-media");
        rt.state.viewer_open = false;
        std::thread::sleep(std::time::Duration::from_secs_f64(
            crate::tap_debounce::TAP_WINDOW.as_secs_f64() + 0.05,
        ));
        assert!(!tick_chrome_tap(&mut rt.state));
        assert!(!rt.state.viewer_tap.is_waiting());
        rt.state.open_viewer(ItemId(4));
        assert!(
            !rt.state.viewer_chrome_hidden,
            "the next viewer opens with its chrome"
        );
    }

    #[test]
    fn a_single_click_toggles_the_chrome_after_the_window() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        click(&mut rt, "viewer-media");
        assert!(!rt.state.viewer_chrome_hidden, "not yet");
        wait_out_tap(&mut rt);
        assert!(rt.state.viewer_chrome_hidden);
        assert_eq!(rt.state.viewer_zoom, 1.0);
    }

    #[test]
    fn distraction_free_mode_hides_the_chrome_and_leaves_one_hint() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_chrome_hidden = true;
        let mut rt = runtime(state);

        for key in [
            "viewer-top-bar",
            "viewer-filmstrip",
            "viewer-transport",
            "viewer-prev",
            "viewer-next",
            "viewer-close",
        ] {
            assert!(
                rt.presented(key).is_none(),
                "{key} is hidden for edge-to-edge viewing"
            );
        }
        assert!(rt.presented("viewer-media").is_some());
        // Zero unnecessary floating "Show controls" / "Exit fullscreen" pill obstructing the photo!
        assert!(rt.presented("viewer-chrome-hint").is_none());

        // Clicking the photo cleanly reveals the controls again, once the double-click window
        // has passed.
        click(&mut rt, "viewer-media");
        assert!(
            rt.state.viewer_chrome_hidden,
            "a click waits for a possible second one"
        );
        wait_out_tap(&mut rt);
        assert!(!rt.state.viewer_chrome_hidden);
        assert!(
            rt.presented("viewer-top-bar").is_some(),
            "clicking the stage brings the chrome back"
        );
    }

    #[test]
    fn fullscreen_is_unobstructed_with_zero_exit_pill() {
        let mut state = video_state();
        state.viewer_chrome_hidden = true;
        state.viewer_fullscreen = true;
        let mut rt = runtime(state);
        rt.set_full_screen(true);
        settle(&mut rt);

        assert!(
            rt.presented("viewer-chrome-hint").is_none(),
            "fullscreen must be 100% unobstructed without a floating Exit fullscreen pill"
        );
        assert!(rt.presented("viewer-media").is_some());
    }

    #[test]
    fn inspector_toggle_docks_the_metadata_pane_beside_the_stage() {
        let mut rt = runtime(video_state());
        assert!(!shown(&rt, "inspector"));

        click(&mut rt, "viewer-inspector-toggle");
        assert!(rt.state.viewer_inspector_open);
        settle(&mut rt);
        assert!(shown(&rt, "inspector"));
        assert!(shown(&rt, "viewer-media"));

        let stage = element(&rt, "viewer-media-stage").rect;
        let inspector = element(&rt, "inspector").rect;
        assert!(
            stage[0] + stage[2] <= inspector[0] + 0.5,
            "the stage ends where the docked inspector begins"
        );

        click(&mut rt, "viewer-inspector-toggle");
        assert!(!rt.state.viewer_inspector_open);
        assert!(!shown(&rt, "inspector"));
    }

    #[test]
    fn compare_mode_shows_both_images_side_by_side() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_compare_item = Some(ItemId(6));
        let mut rt = runtime(state);

        for key in [
            "viewer-compare-stage",
            "viewer-compare-primary",
            "viewer-compare-secondary",
            "viewer-compare-media",
            "viewer-compare-exit",
        ] {
            assert!(rt.presented(key).is_some(), "{key} is presented");
        }

        let primary = element(&rt, "viewer-compare-primary").rect;
        let secondary = element(&rt, "viewer-compare-secondary").rect;
        assert!(
            primary[0] + primary[2] <= secondary[0] + 0.5,
            "the comparison image sits to the right of the primary"
        );
        assert_eq!(
            element(&rt, "viewer-compare-secondary-label")
                .text
                .as_deref(),
            Some("clip 6 · 2160 × 3840")
        );

        click(&mut rt, "viewer-compare-exit");
        assert_eq!(rt.state.viewer_compare_item, None);
        assert!(
            !shown(&rt, "viewer-compare-stage"),
            "the comparator closes and the single stage returns"
        );
        assert!(shown(&rt, "viewer-filmstrip"));
    }

    #[test]
    fn compare_ignores_the_active_item_and_missing_items() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_compare_item = Some(ItemId(4));
        let rt = runtime(state);
        assert!(
            rt.presented("viewer-compare-stage").is_none(),
            "an item never compares against itself"
        );

        let mut state = viewer_state(MediaKind::Image);
        state.viewer_compare_item = Some(ItemId(99));
        let rt = runtime(state);
        assert!(
            rt.presented("viewer-compare-stage").is_none(),
            "a comparison item outside the window falls back to the single stage"
        );
    }

    #[test]
    fn compare_button_compares_against_the_neighbouring_item() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        assert!(rt.presented("viewer-compare-stage").is_none());

        click(&mut rt, "viewer-compare");
        assert_eq!(rt.state.viewer_compare_item, Some(ItemId(5)));
        assert!(rt.presented("viewer-compare-stage").is_some());

        click(&mut rt, "viewer-compare");
        assert_eq!(rt.state.viewer_compare_item, None);
        assert!(rt.presented("viewer-compare-stage").is_none());
    }

    #[test]
    fn compare_button_falls_back_to_the_previous_item_at_the_end() {
        let mut state = viewer_state(MediaKind::Image);
        state.selected_item = Some(ItemId(11));
        let mut rt = runtime(state);

        click(&mut rt, "viewer-compare");
        assert_eq!(rt.state.viewer_compare_item, Some(ItemId(10)));
    }

    /// A full item detail with the given pixel dimensions, for the meta preference test.
    fn detail(id: u32, width: u32, height: u32) -> phoenix_core::Item {
        phoenix_core::Item {
            id: ItemId(id),
            eagle_id: phoenix_core::EagleId(format!("EAGLE{id:010}")),
            name: format!("clip {id}"),
            ext: "jpg".to_string(),
            kind: MediaKind::Image,
            size_bytes: 1_048_576,
            width,
            height,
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
        }
    }

    #[test]
    fn item_meta_prefers_full_detail_dimensions_and_keeps_the_position() {
        let mut state = viewer_state(MediaKind::Image);
        let item = state
            .store
            .resident()
            .find(|item| item.id == ItemId(4))
            .cloned()
            .expect("item 4 is in the window");

        state.selected_item_detail = Some(detail(4, 4000, 6000));
        assert_eq!(
            item_meta(&state, &item, Some(14), 66),
            "15 / 66 · 4000 × 6000 · PNG",
            "the detail's real dimensions win over the summary"
        );

        // A detail for another item must not leak into this item's meta line.
        state.selected_item_detail = Some(detail(3, 1, 2));
        assert_eq!(item_meta(&state, &item, None, 0), "2160 × 3840 · PNG");

        state.selected_item_detail = None;
        assert_eq!(
            item_meta(&state, &item, Some(0), 12),
            "1 / 12 · 2160 × 3840 · PNG"
        );
    }

    #[test]
    fn item_meta_shows_the_edited_size_of_a_turned_or_cropped_picture() {
        let mut state = viewer_state(MediaKind::Image);
        let item = state
            .store
            .resident()
            .find(|item| item.id == ItemId(4))
            .cloned()
            .expect("item 4 is in the window");
        state
            .item_edits
            .insert(item.id, phoenix_core::ItemEdit::default().rotate_cw());
        assert_eq!(
            item_meta(&state, &item, None, 0),
            "3840 × 2160 (edited) · PNG",
            "the turned picture, not the file's own size"
        );
        state.item_edits.insert(
            item.id,
            phoenix_core::ItemEdit {
                crop: Some(phoenix_core::CropRect::from_norm(0.0, 0.0, 0.5, 1.0)),
                ..Default::default()
            },
        );
        assert_eq!(
            item_meta(&state, &item, None, 0),
            "1080 × 3840 (edited) · PNG"
        );
    }

    #[test]
    fn canvas_and_chrome_match_the_dark_glass_design() {
        let rt = runtime(video_state());
        let canvas = element(&rt, "viewer");
        assert_eq!(
            canvas.fill.hex(),
            "#050508ff",
            "the canvas is pure OLED darkroom"
        );
        let bar = element(&rt, "viewer-top-bar");
        assert_eq!(
            [bar.rect[0], bar.rect[2], bar.rect[3]],
            [0.0, 1440.0, TOP_BAR_HEIGHT],
            "the top bar is a full-width, square-cornered desktop bar"
        );
        assert_eq!(bar.radius, 0.0, "the top bar has no pill rounding");
        assert_eq!(
            bar.border_color,
            Some(rgba(255, 255, 255, 0.08)),
            "the top bar closes with a hairline"
        );
        assert_eq!(
            element(&rt, "viewer-transport-capsule").backdrop_blur,
            24.0,
            "the transport bar is frosted"
        );
    }

    #[test]
    fn interactive_controls_are_labelled_focusable_buttons() {
        let rt = runtime(video_state());
        for key in [
            "viewer-close",
            "viewer-slideshow",
            "viewer-compare",
            "viewer-fav",
            "viewer-reveal",
            "viewer-open-external",
            "viewer-inspector-toggle",
            "viewer-fullscreen",
            "viewer-prev",
            "viewer-next",
            "viewer-play",
            "viewer-progress",
            "filmstrip-0",
            "filmstrip-10",
        ] {
            let info = element(&rt, key);
            let role = if key == "viewer-progress" {
                "slider"
            } else {
                "button"
            };
            assert_eq!(info.role, role, "{key} has the {role} role");
            assert!(
                info.label.as_deref().is_some_and(|label| !label.is_empty()),
                "{key} has an accessible label"
            );
            assert!(info.focusable, "{key} is keyboard focusable");
        }
        // Image-only tools are labelled buttons on a still (videos hide them).
        let rt = runtime(viewer_state(MediaKind::Image));
        for key in IMAGE_TOOL_BUTTONS {
            let info = element(&rt, key);
            let role = if key == "viewer-progress" {
                "slider"
            } else {
                "button"
            };
            assert_eq!(info.role, role, "{key} has the {role} role");
            assert!(info.focusable, "{key} is keyboard focusable");
        }
    }

    /// Asserts every direct child of the control keyed `key` sits on that control's centre within
    /// half a point, so an icon or text label is optically centred rather than leaning to a corner.
    fn assert_child_is_centred(rt: &Runtime<DesktopState>, key: &str) {
        let elements = rt.elements();
        let parent = elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} is presented"));
        let prefix = format!("{}/", parent.path);
        let [px, py, pw, ph] = parent.rect;
        // A labelled control centres its icon, label and disclosure as one run.
        let mut left = f32::INFINITY;
        let mut right = f32::NEG_INFINITY;
        let mut children = 0;
        for child in elements.iter().filter(|e| e.path.starts_with(&prefix)) {
            // Deeper descendants are not this control's own icon or label.
            if child.path[prefix.len()..].contains('/') {
                continue;
            }
            children += 1;
            let [cx, cy, cw, ch] = child.rect;
            left = left.min(cx);
            right = right.max(cx + cw);
            let dy = (cy + ch / 2.0) - (py + ph / 2.0);
            assert!(
                dy.abs() <= 0.5,
                "{key}'s child {} is off centre by {dy}",
                child.path
            );
        }
        assert!(children > 0, "{key} draws a child to centre");
        let dx = (left + right) / 2.0 - (px + pw / 2.0);
        assert!(dx.abs() <= 0.5, "{key}'s content is off centre by {dx}");
    }

    #[test]
    fn chrome_controls_centre_their_children() {
        let rt = runtime(video_state());
        for key in [
            "viewer-close",
            "viewer-slideshow",
            "viewer-compare",
            "viewer-fav",
            "viewer-reveal",
            "viewer-open-external",
            "viewer-inspector-toggle",
            "viewer-fullscreen",
            "viewer-prev",
            "viewer-next",
            "viewer-play",
        ] {
            assert_child_is_centred(&rt, key);
        }
        let rt = runtime(viewer_state(MediaKind::Image));
        for key in IMAGE_TOOL_BUTTONS {
            assert_child_is_centred(&rt, key);
        }
    }

    #[test]
    fn light_mode_keeps_readable_dark_room_viewer_chrome() {
        use crate::theme::{composite_over, contrast_ratio};

        let mut state = video_state();
        state.dark = false;
        let rt = runtime(state);

        let top_bar_bg = composite_over(element(&rt, "viewer-top-bar").fill, VIEWER_CANVAS);
        let title_ink = element(&rt, "viewer-title").text_color.expect("title ink");
        let meta_ink = element(&rt, "viewer-meta").text_color.expect("meta ink");
        let mut still = viewer_state(MediaKind::Image);
        still.dark = false;
        let still_rt = runtime(still);
        let zoom_bg = composite_over(element(&still_rt, "viewer-zoom-group").fill, top_bar_bg);
        let zoom_ink = element(&still_rt, "viewer-zoom-level-text")
            .text_color
            .expect("zoom level ink");
        let transport_bg =
            composite_over(element(&rt, "viewer-transport-capsule").fill, VIEWER_CANVAS);
        let pos_ink = element(&rt, "viewer-position")
            .text_color
            .expect("position ink");

        assert!(
            contrast_ratio(title_ink, top_bar_bg) >= 4.5,
            "light-mode viewer title contrast {:.2}:1",
            contrast_ratio(title_ink, top_bar_bg)
        );
        assert!(
            contrast_ratio(meta_ink, top_bar_bg) >= 4.5,
            "light-mode viewer meta contrast {:.2}:1",
            contrast_ratio(meta_ink, top_bar_bg)
        );
        assert!(
            contrast_ratio(zoom_ink, zoom_bg) >= 4.5,
            "light-mode viewer zoom readout contrast {:.2}:1",
            contrast_ratio(zoom_ink, zoom_bg)
        );
        assert!(
            contrast_ratio(pos_ink, transport_bg) >= 4.5,
            "light-mode viewer transport timecode contrast {:.2}:1",
            contrast_ratio(pos_ink, transport_bg)
        );
        // Dark-room transport capsule must not flip to a white pill in light mode.
        assert!(
            transport_bg.luminance() < 0.1,
            "transport capsule should stay dark-room, got luminance {:.3}",
            transport_bg.luminance()
        );
    }

    #[test]
    fn every_control_stays_within_the_window_bounds() {
        for (width, height) in [(1440.0, 900.0), (1024.0, 720.0)] {
            let mut rt = Runtime::new(video_state(), view, (width, height), Env::new(true, 1.0));
            rt.frame(0.0);

            for key in [
                "viewer-top-bar",
                "viewer-close",
                "viewer-title",
                "viewer-meta",
                "viewer-actions",
                "viewer-slideshow",
                "viewer-compare",
                "viewer-fav",
                "viewer-reveal",
                "viewer-open-external",
                "viewer-inspector-toggle",
                "viewer-fullscreen",
                "viewer-prev",
                "viewer-media",
                "viewer-next",
                "viewer-filmstrip",
                "filmstrip-0",
                "filmstrip-10",
                "viewer-transport",
                "viewer-play",
                "viewer-position",
                "viewer-progress",
                "viewer-timecode",
            ] {
                let ([x, y, w, h], _) = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("{key} is presented at {width}x{height}"));
                assert!(w > 0.0 && h > 0.0, "{key} has a drawn box");
                assert!(
                    x >= -0.5 && y >= -0.5,
                    "{key} starts inside the window at {width}x{height}: ({x}, {y})"
                );
                assert!(
                    x + w <= width + 0.5 && y + h <= height + 0.5,
                    "{key} ends inside the window at {width}x{height}: ({}, {})",
                    x + w,
                    y + h
                );
            }
        }
        let mut rt = Runtime::new(
            viewer_state(MediaKind::Image),
            view,
            (1024.0, 720.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        for key in IMAGE_TOOL_BUTTONS {
            let ([x, y, w, h], _) = rt.presented(key).expect("image tool presented");
            assert!(
                x >= -0.5 && y >= -0.5 && x + w <= 1024.5 && y + h <= 720.5,
                "{key}"
            );
        }
    }

    // ── real video frames in the viewer ──────────────────────────────────────────────────

    fn frame_strip() -> crate::video_scrub::ScrubStrip {
        crate::video_scrub::ScrubStrip {
            frames: (0..crate::video_scrub::SCRUB_FRAMES)
                .map(|i| crate::video_scrub::ScrubFrameData {
                    width: 4,
                    height: 2,
                    rgba: vec![20 + i as u8; 4 * 2 * 4].into(),
                })
                .collect(),
        }
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("condition not reached in time");
    }

    #[test]
    fn a_video_shows_real_frames_that_follow_the_timeline_and_play_steps_through_them() {
        let path = std::env::temp_dir().join(format!("suzaku-scrub-{}.mp4", std::process::id()));
        std::fs::write(&path, b"not really a video").expect("temp file");
        let mut state = file_state(MediaKind::Video, "mp4", &path);
        state.scrub =
            crate::video_scrub::ScrubHub::with_extractor(std::sync::Arc::new(
                |_| Ok(frame_strip()),
            ));
        let mut rt = runtime(state);
        wait_until(|| rt.state.scrub.has_strip(ItemId(4)));
        // The strip landing wakes the UI; the poll hook turns that into a rebuild.
        let mut seen = 0;
        wait_until(|| rt.state.scrub.take_dirty(&mut seen));
        rt.invalidate();
        rt.frame(0.1);
        rt.frame(0.2);
        assert!(
            rt.presented("viewer-scrub-frame").is_some(),
            "a real frame is drawn over the poster once the strip is cached"
        );
        assert_eq!(rt.state.scrub.viewer_frame(ItemId(4)), Some(0));

        // Pressing the timeline a quarter of the way in jumps to floor(0.25 * 15) = frame 3.
        let ([x, y, w, h], _) = rt.presented("viewer-progress").expect("track is drawn");
        rt.pointer_down(x + w * 0.25, y + h * 0.5);
        rt.pointer_up(x + w * 0.25, y + h * 0.5);
        rt.frame(0.3);
        assert_eq!(rt.state.scrub.viewer_frame(ItemId(4)), Some(3));
        assert_eq!(rt.state.scrub.viewer_display.rgba()[0], 20 + 3);
        let ([x, y, w, h], _) = rt.presented("viewer-progress").expect("track is drawn");
        rt.pointer_down(x + w * 0.75, y + h * 0.5);
        rt.pointer_up(x + w * 0.75, y + h * 0.5);
        rt.frame(0.4);
        assert_eq!(
            rt.state.scrub.viewer_frame(ItemId(4)),
            Some(11),
            "floor(0.75 * 15)"
        );

        // Play steps through the frames as the transport advances (4x so the test is short).
        let item = summary(4, MediaKind::Video, Some(150_000));
        with_playback(ItemId(4), 150_000, |p| {
            p.scrub_to(0);
            p.set_rate(MAX_PLAYBACK_RATE);
        });
        // The persisted rate is the transport's source of truth.
        rt.state.prefs.video_rate = MAX_PLAYBACK_RATE;
        rt.state.scrub.viewer_set_fraction(ItemId(4), 0.0);
        click(&mut rt, "viewer-play");
        assert!(playback_state_for(&item).playing);
        let mut seen = vec![rt.state.scrub.viewer_frame(ItemId(4)).unwrap()];
        for step in 1..=120 {
            assert!(
                tick_playback(&rt.state, step as f64 * 0.25),
                "playing keeps the poll busy"
            );
            let frame = rt.state.scrub.viewer_frame(ItemId(4)).unwrap();
            if seen.last() != Some(&frame) {
                seen.push(frame);
            }
        }
        assert!(seen.len() >= 8, "play walked through many frames: {seen:?}");
        assert!(
            seen.windows(2).all(|w| w[1] == w[0] + 1),
            "one frame at a time: {seen:?}"
        );
        let position = playback_state_for(&item).position_ms;
        assert!(
            (119_000..=121_000).contains(&position),
            "120 ticks of 250ms at 4x = 120s, got {position}"
        );
        assert_eq!(
            rt.state.scrub.viewer_frame(ItemId(4)),
            Some(((position as f64 / 150_000.0) * 15.0).floor() as usize)
        );

        // Move pointer over the stage to reveal the overlay while playing, then click Pause.
        let stage = element(&rt, "viewer-video-stage").rect;
        rt.pointer_move(stage[0] + stage[2] * 0.5, stage[1] + stage[3] * 0.5);
        rt.frame(0.0);
        click(&mut rt, "viewer-play");
        assert!(!tick_playback(&rt.state, 99.0));
        assert!(rt.presented("viewer-video-stage").is_some());
        assert!(rt.presented("viewer-open-external").is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn without_a_decoder_the_viewer_keeps_the_poster_and_the_actions() {
        let path = std::env::temp_dir().join(format!("suzaku-noscrub-{}.mp4", std::process::id()));
        std::fs::write(&path, b"not really a video").expect("temp file");
        let mut state = file_state(MediaKind::Video, "mp4", &path);
        state.scrub = crate::video_scrub::ScrubHub::with_extractor(std::sync::Arc::new(|_| {
            Err(crate::video_scrub::ExtractError::Unavailable)
        }));
        let mut rt = runtime(state);
        wait_until(|| !rt.state.scrub.job_running());
        rt.frame(0.1);
        assert!(
            rt.presented("viewer-scrub-frame").is_none(),
            "no strip: just the poster"
        );
        assert!(rt.presented("viewer-video-stage").is_some());
        assert!(rt.presented("viewer-open-external").is_some());
        click(&mut rt, "viewer-play");
        assert!(playback_state_for(&summary(4, MediaKind::Video, Some(150_000))).playing);
        assert!(
            tick_playback(&rt.state, 1.0),
            "the transport still advances without frames"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_filmstrip_reveals_the_selection_in_a_long_window() {
        let mut state = DesktopState {
            viewer_open: true,
            ..DesktopState::default()
        };
        state.set_window_items(
            (0..80)
                .map(|id| {
                    let mut s = summary(id, MediaKind::Image, None);
                    s.width = 1800;
                    s.height = 1000;
                    s
                })
                .collect(),
        );
        state.selected_item = Some(ItemId(40));
        let mut rt = runtime(state);
        rt.update(reveal_filmstrip_selection);
        for _ in 0..30 {
            rt.frame(0.0);
        }
        assert_eq!(rt.state.filmstrip_revealed, Some(ItemId(40)));
        let dock = rt.presented("viewer-filmstrip-dock").expect("dock").0;
        assert!(
            dock[0] >= -0.5 && dock[0] + dock[2] <= 1440.5,
            "dock inside: {dock:?}"
        );
        let tile = rt.presented("filmstrip-40").expect("active tile").0;
        assert!(
            tile[0] >= dock[0] - 0.5 && tile[0] + tile[2] <= dock[0] + dock[2] + 0.5,
            "the active tile is scrolled into view: {tile:?} in {dock:?}"
        );
        // A later selection change is revealed once.
        rt.state.selected_item = Some(ItemId(70));
        rt.update(reveal_filmstrip_selection);
        assert_eq!(rt.state.filmstrip_revealed, Some(ItemId(70)));
    }

    #[test]
    fn moving_over_the_video_controls_keeps_them_awake() {
        let mut state = video_state();
        state.viewer_clock_s = 42.0;
        let mut rt = runtime(state);
        let (x, y) = rt.find("viewer-transport").expect("transport");
        rt.pointer_move(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.last_viewer_pointer_move_s, 42.0);
    }

    #[test]
    fn detached_viewer_reveals_filmstrip_independently_of_main_viewer() {
        let mut state = video_state();
        state.viewer_open = false;
        state.viewer_detached = true;
        state.selected_item = Some(ItemId(2));
        let mut rt = Runtime::new(
            state,
            detached_viewer_view,
            (1120.0, 780.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        // Main poll must not clear or consume the detached viewer's filmstrip reveal.
        rt.update(reveal_filmstrip_selection);
        assert_eq!(rt.state.filmstrip_revealed, None);
        rt.update(reveal_detached_filmstrip_selection);
        assert_eq!(rt.state.detached_filmstrip_revealed, Some(ItemId(2)));
        assert_eq!(rt.state.filmstrip_revealed, None);
        // Closing resets detached_filmstrip_revealed so reopening reveals again.
        rt.state.viewer_detached = false;
        rt.update(reveal_detached_filmstrip_selection);
        assert_eq!(rt.state.detached_filmstrip_revealed, None);
    }

    // ── pro transport: speed, A–B repeat, VLC keys, mute, dock layout ────────────────────

    fn key(k: rune::Key) -> rune::KeyEvent {
        rune::KeyEvent {
            key: k,
            mods: rune::Mods::default(),
        }
    }

    fn key_with(k: rune::Key, mods: rune::Mods) -> rune::KeyEvent {
        rune::KeyEvent { key: k, mods }
    }

    fn text_key(t: &str) -> rune::KeyEvent {
        key(rune::Key::Text(t.to_string()))
    }

    fn fallback_pos() -> u64 {
        playback_state_for(&summary(4, MediaKind::Video, Some(60_000))).position_ms
    }

    #[test]
    fn speed_ladder_walks_slow_mo_through_fast_forward() {
        let mut rate = MIN_PLAYBACK_RATE;
        let mut walked = vec![rate];
        for _ in 0..12 {
            rate = speed_step(rate, 1);
            if walked.last() != Some(&rate) {
                walked.push(rate);
            }
        }
        assert_eq!(
            walked,
            SPEED_LADDER.to_vec(),
            "] climbs every rung and stops at 4×"
        );
        assert_eq!(
            speed_step(MIN_PLAYBACK_RATE, -1),
            MIN_PLAYBACK_RATE,
            "[ stops at 0.1×"
        );
        assert_eq!(speed_step(1.0, -1), 0.75);
        assert_eq!(
            speed_step(0.3, -1),
            0.25,
            "off-ladder rates snap to the next rung"
        );
        assert_eq!(speed_step(2.5, 0), 1.0, "= resets to 1×");
        assert_eq!(clamp_rate(0.01), MIN_PLAYBACK_RATE);
        assert_eq!(clamp_rate(f32::NAN), 1.0);
        let labels: Vec<String> = SPEED_LADDER.iter().map(|r| format_rate(*r)).collect();
        assert_eq!(
            labels,
            [
                "0.1×", "0.25×", "0.5×", "0.75×", "1×", "1.25×", "1.5×", "2×", "3×", "4×"
            ]
        );
        let mut pb = PlaybackState::for_duration(1_000);
        assert_eq!(
            pb.set_rate(0.1),
            0.1,
            "the fallback transport accepts slow-mo"
        );
    }

    #[test]
    fn bracket_and_equals_keys_step_and_reset_the_persisted_speed() {
        let mut rt = runtime(video_state());
        assert!(handle_video_key(&mut rt.state, &text_key("[")));
        assert_eq!(rt.state.prefs.video_rate, 0.75);
        assert_eq!(rt.state.status_toast.as_deref(), Some("Speed 0.75×"));
        for _ in 0..3 {
            handle_video_key(&mut rt.state, &text_key("["));
        }
        assert_eq!(
            rt.state.prefs.video_rate, 0.1,
            "slow-mo bottoms out at 0.1×"
        );
        assert_eq!(
            playback_state_for(&summary(4, MediaKind::Video, Some(60_000))).rate,
            0.1,
            "the fallback transport plays at the persisted rate"
        );
        handle_video_key(&mut rt.state, &text_key("]"));
        assert_eq!(rt.state.prefs.video_rate, 0.25);
        handle_video_key(&mut rt.state, &text_key("="));
        assert_eq!(rt.state.prefs.video_rate, 1.0);
        handle_video_key(&mut rt.state, &text_key("]"));
        handle_video_key(&mut rt.state, &key(rune::Key::Backspace));
        assert_eq!(
            rt.state.prefs.video_rate, 1.0,
            "Backspace resets the speed too"
        );

        // The dock's speed stepper does the same (shown on a wide landscape stage).
        let mut rt = runtime(long_clip_state(1920, 1080));
        click(&mut rt, "viewer-speed-down");
        assert_eq!(rt.state.prefs.video_rate, 0.75);
        click(&mut rt, "viewer-speed-up");
        click(&mut rt, "viewer-speed-up");
        assert_eq!(rt.state.prefs.video_rate, 1.25);
        assert_eq!(
            element(&rt, "viewer-speed-label").text.as_deref(),
            Some("1.25×")
        );
    }

    #[test]
    fn ab_state_machine_sets_a_then_b_then_clears() {
        let ab = AbLoop::Off.cycle(12_000);
        assert_eq!(ab, AbLoop::A { a_ms: 12_000 });
        assert_eq!(ab.label(), "A 0:12 → …");
        assert_eq!(
            ab.cycle(12_100),
            ab,
            "a span under 200ms keeps waiting for B"
        );
        let looping = ab.cycle(24_000);
        assert_eq!(
            looping,
            AbLoop::Looping {
                a_ms: 12_000,
                b_ms: 24_000
            }
        );
        assert_eq!(looping.label(), "A 0:12–0:24");
        assert_eq!(
            AbLoop::A { a_ms: 24_000 }.cycle(12_000),
            AbLoop::Looping {
                a_ms: 12_000,
                b_ms: 24_000
            },
            "B before A swaps the ends"
        );
        assert_eq!(looping.cycle(5_000), AbLoop::Off);
        assert_eq!(AbLoop::Off.label(), "A–B");

        assert_eq!(looping.enforce(23_999, None), None);
        assert_eq!(
            looping.enforce(24_000, None),
            Some(12_000),
            "reaching B jumps to A"
        );
        assert_eq!(
            looping.enforce(0, Some(23_990)),
            Some(12_000),
            "a wrap from B returns to A"
        );
        assert_eq!(
            looping.enforce(0, Some(15_000)),
            None,
            "a manual seek before A is honoured"
        );
        assert_eq!(AbLoop::A { a_ms: 1 }.enforce(99_000, None), None);
    }

    #[test]
    fn ab_repeat_loops_playback_and_resets_on_item_switch() {
        let mut rt = runtime(video_state());
        with_playback(ItemId(4), 60_000, |p| {
            p.scrub_to(10_000);
        });
        assert!(handle_video_key(&mut rt.state, &text_key("b")));
        assert_eq!(active_video_ab_loop(&rt.state), AbLoop::A { a_ms: 10_000 });
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap()
                .starts_with("Set A")
        );
        with_playback(ItemId(4), 60_000, |p| {
            p.scrub_to(12_000);
        });
        let shift = rune::Mods {
            shift: true,
            ..rune::Mods::default()
        };
        assert!(handle_video_key(
            &mut rt.state,
            &key_with(rune::Key::Text("L".into()), shift)
        ));
        assert_eq!(
            active_video_ab_loop(&rt.state),
            AbLoop::Looping {
                a_ms: 10_000,
                b_ms: 12_000
            }
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap()
                .contains("Looping A–B")
        );

        // Timeline shows the section and both markers; the button reads the range.
        rt.invalidate();
        rt.frame(0.0);
        for key in [
            "viewer-ab-segment",
            "viewer-ab-marker-a",
            "viewer-ab-marker-b",
        ] {
            assert!(rt.presented(key).is_some(), "{key} is drawn");
        }
        // The 9:16 portrait stage moves the options to a second row instead of dropping them.
        assert!(
            rt.presented("viewer-transport-options").is_some(),
            "two-row dock"
        );
        assert_eq!(
            element(&rt, "viewer-ab-label").text.as_deref(),
            Some("A 0:10–0:12")
        );

        // Playing through B jumps back to A, over and over.
        toggle_active_video_playback(&mut rt.state);
        let mut wrapped = 0;
        let mut last = fallback_pos();
        for step in 0..60 {
            tick_playback(&rt.state, step as f64 * 0.1);
            let pos = fallback_pos();
            assert!(
                (10_000..12_000).contains(&pos),
                "stays inside A–B, got {pos}"
            );
            if pos < last {
                wrapped += 1;
            }
            last = pos;
        }
        assert!(wrapped >= 2, "looped back to A repeatedly ({wrapped})");
        assert!(playback_state_for(&summary(4, MediaKind::Video, Some(60_000))).playing);

        // Third press clears.
        cycle_active_video_ab_loop(&mut rt.state);
        assert_eq!(active_video_ab_loop(&rt.state), AbLoop::Off);
        assert_eq!(rt.state.status_toast.as_deref(), Some("Cleared A–B repeat"));

        // A repeat belongs to its clip: switching item drops it.
        cycle_active_video_ab_loop(&mut rt.state);
        assert_ne!(active_video_ab_loop(&rt.state), AbLoop::Off);
        rt.state.selected_item = Some(ItemId(5));
        tick_playback(&rt.state, 100.0);
        rt.state.selected_item = Some(ItemId(4));
        assert_eq!(active_video_ab_loop(&rt.state), AbLoop::Off);
        assert!(clear_active_video_ab_loop(&mut rt.state));
    }

    #[test]
    fn vlc_arrow_keys_seek_by_modifier_and_n_p_change_item() {
        use rune::{Key, Mods};
        let mut rt = runtime(video_state());
        assert!(
            rt.state.prefs.video_arrow_seek,
            "VLC arrows are the default"
        );
        let seek_from_30s = |rt: &mut Runtime<DesktopState>, ev: rune::KeyEvent| -> u64 {
            with_playback(ItemId(4), 60_000, |p| {
                p.scrub_to(30_000);
            });
            assert!(handle_video_key(&mut rt.state, &ev));
            assert_eq!(
                rt.state.selected_item,
                Some(ItemId(4)),
                "a seek never changes item"
            );
            fallback_pos()
        };
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        let alt = Mods {
            alt: true,
            ..Mods::default()
        };
        let ctrl = Mods {
            ctrl: true,
            cmd: true,
            ..Mods::default()
        };
        assert_eq!(seek_from_30s(&mut rt, key(Key::Left)), 25_000);
        assert_eq!(seek_from_30s(&mut rt, key(Key::Right)), 35_000);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Left, shift)), 27_000);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Right, shift)), 33_000);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Left, alt)), 20_000);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Right, alt)), 40_000);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Left, ctrl)), 0);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Right, ctrl)), 60_000);
        assert_eq!(seek_from_30s(&mut rt, text_key("j")), 20_000);
        assert_eq!(video_key_action(&text_key("l"), true), None);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Right, alt)), 40_000);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap()
                .starts_with("+10s · 0:40")
        );
        assert_eq!(
            seek_from_30s(&mut rt, text_key(".")),
            30_033,
            "frame step forward"
        );
        assert_eq!(
            seek_from_30s(&mut rt, text_key("e")),
            30_033,
            "E steps a frame too"
        );
        assert_eq!(seek_from_30s(&mut rt, text_key(",")), 29_967);
        assert_eq!(
            seek_from_30s(&mut rt, key(Key::Media(rune::MediaKey::FastForward))),
            40_000
        );

        // N / P (and Page Down / Up) always change item, even with arrow seeking on.
        assert!(handle_video_key(&mut rt.state, &text_key("n")));
        assert_eq!(rt.state.selected_item, Some(ItemId(5)));
        rt.state.selected_item = Some(ItemId(4));
        assert!(handle_video_key(&mut rt.state, &text_key("p")));
        assert_eq!(rt.state.selected_item, Some(ItemId(3)));
        rt.state.selected_item = Some(ItemId(4));
        assert!(handle_video_key(&mut rt.state, &key(Key::PageDown)));
        assert_eq!(rt.state.selected_item, Some(ItemId(5)));
        rt.state.selected_item = Some(ItemId(4));

        // Arrow seeking off: plain arrows are left to item navigation, modifiers still seek.
        rt.state.prefs.video_arrow_seek = false;
        assert!(!handle_video_key(&mut rt.state, &key(Key::Left)));
        assert!(!handle_video_key(&mut rt.state, &key(Key::Right)));
        assert!(!handle_video_key(&mut rt.state, &key(Key::Up)));
        assert_eq!(video_key_action(&key(Key::Right), false), None);
        assert_eq!(seek_from_30s(&mut rt, key_with(Key::Right, shift)), 33_000);

        // Ctrl+letter stays with the app's own shortcuts.
        assert_eq!(
            video_key_action(&key_with(Key::Text("l".into()), ctrl), true),
            None
        );
        // Images never take video keys.
        let mut image = viewer_state(MediaKind::Image);
        assert!(!handle_video_key(&mut image, &key(Key::Left)));
    }

    #[test]
    fn space_k_media_keys_and_volume_arrows_drive_the_transport() {
        use rune::{Key, MediaKey};
        let mut rt = runtime(video_state());
        let playing = || playback_state_for(&summary(4, MediaKind::Video, Some(60_000))).playing;
        handle_video_key(&mut rt.state, &text_key("k"));
        assert!(playing());
        assert_eq!(video_wake_interval(&rt.state), Some(VIDEO_WAKE_INTERVAL));
        handle_video_key(&mut rt.state, &text_key(" "));
        assert!(!playing());
        assert_eq!(video_wake_interval(&rt.state), None);
        handle_video_key(&mut rt.state, &key(Key::Media(MediaKey::PlayPause)));
        assert!(playing());
        handle_video_key(&mut rt.state, &key(Key::Media(MediaKey::Play)));
        assert!(playing(), "Play never pauses");
        handle_video_key(&mut rt.state, &key(Key::Media(MediaKey::Stop)));
        assert!(!playing());
        assert_eq!(fallback_pos(), 0);
        handle_video_key(&mut rt.state, &key(Key::Media(MediaKey::Next)));
        assert_eq!(rt.state.selected_item, Some(ItemId(5)));
        rt.state.selected_item = Some(ItemId(4));

        rt.state.prefs.video_volume = 0.5;
        handle_video_key(&mut rt.state, &key(Key::Up));
        assert!((rt.state.prefs.video_volume - 0.6).abs() < 1e-4);
        assert_eq!(rt.state.status_toast.as_deref(), Some("Volume 60%"));
        handle_video_key(&mut rt.state, &key(Key::Down));
        handle_video_key(&mut rt.state, &key(Key::Down));
        assert!((rt.state.prefs.video_volume - 0.4).abs() < 1e-4);
    }

    #[test]
    fn mute_persists_and_global_mute_overrides_until_unmuted() {
        let mut rt = runtime(video_state());
        assert!(!effective_video_mute(&rt.state.prefs));
        handle_video_key(&mut rt.state, &text_key("m"));
        assert!(rt.state.prefs.video_muted, "M persists the mute");
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(
            element(&rt, "viewer-mute").label.as_deref(),
            Some("Unmute (M)")
        );
        click(&mut rt, "viewer-mute");
        assert!(!rt.state.prefs.video_muted);

        // Global Mute (Settings) mutes every surface even though the player itself is unmuted.
        rt.state.prefs.video_global_mute = true;
        rt.invalidate();
        rt.frame(0.0);
        assert!(effective_video_mute(&rt.state.prefs));
        assert_eq!(
            element(&rt, "viewer-mute").label.as_deref(),
            Some("Unmute (M)")
        );
        // Unmuting from the player lifts Global Mute so sound comes back at once.
        click(&mut rt, "viewer-mute");
        assert!(!rt.state.prefs.video_global_mute && !rt.state.prefs.video_muted);
        assert!(!effective_video_mute(&rt.state.prefs));

        // Unmuting at zero volume restores an audible level.
        rt.state.prefs.video_muted = true;
        rt.state.prefs.video_volume = 0.0;
        toggle_active_video_mute(&mut rt.state);
        assert!(rt.state.prefs.video_volume > 0.5);
    }

    #[test]
    fn open_in_default_player_is_always_in_the_dock_for_videos() {
        let path = std::env::temp_dir().join(format!("suzaku-dock-{}.mp4", std::process::id()));
        std::fs::write(&path, b"not really a video").expect("temp file");
        let mut rt = runtime(file_state(MediaKind::Video, "mp4", &path));
        let info = element(&rt, "viewer-video-external");
        assert_eq!(info.label.as_deref(), Some("Open in Default Player"));
        assert!(
            rt.presented("viewer-video-fallback-pill").is_none(),
            "no failure card for a clip that is not failing"
        );
        assert_eq!(
            element(&rt, "viewer-open-external").label.as_deref(),
            Some("Open in Default Player")
        );
        click(&mut rt, "viewer-video-external");
        let requests = rt.take_path_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, path);
        assert_eq!(requests[0].action, rune::PathAction::Open);

        // Chrome hidden (fullscreen-style) still keeps the dock's button.
        rt.state.viewer_chrome_hidden = true;
        rt.invalidate();
        rt.frame(0.0);
        assert!(!shown(&rt, "viewer-open-external"), "top bar is hidden");
        assert!(
            rt.presented("viewer-video-external").is_some(),
            "dock keeps it"
        );
        std::fs::remove_file(&path).ok();
    }

    const DOCK_KEYS: [&str; 21] = [
        "viewer-transport-capsule",
        "viewer-progress",
        "viewer-progress-thumb",
        "viewer-skip-back",
        "viewer-skip-back-5",
        "viewer-play",
        "viewer-skip-fwd-5",
        "viewer-skip-fwd",
        "viewer-step-back",
        "viewer-step-fwd",
        "viewer-timecode",
        "viewer-ab-loop",
        "viewer-speed-down",
        "viewer-speed",
        "viewer-speed-up",
        "viewer-loop",
        "viewer-mute",
        "viewer-volume-bar",
        "viewer-video-external",
        "viewer-video-fullscreen",
        "viewer-ab-marker-b",
    ];

    /// Every dock control that is drawn sits inside the video stage; returns how many were.
    fn assert_dock_inside_stage(rt: &Runtime<DesktopState>, what: &str) -> usize {
        let ([sx, sy, sw, sh], _) = rt.presented("viewer-video-stage").expect("stage");
        let mut drawn = 0;
        for key in DOCK_KEYS {
            let Some(([x, y, w, h], _)) = rt.presented(key) else {
                continue;
            };
            drawn += 1;
            assert!(
                x >= sx - 0.5 && y >= sy - 0.5 && x + w <= sx + sw + 0.5 && y + h <= sy + sh + 0.5,
                "{what}: {key} ({x}, {y}, {w}, {h}) overflows the stage ({sx}, {sy}, {sw}, {sh})"
            );
        }
        for key in [
            "viewer-play",
            "viewer-mute",
            "viewer-video-external",
            "viewer-video-fullscreen",
        ] {
            assert!(rt.presented(key).is_some(), "{what}: {key} always stays");
        }
        // Text widths are estimated: each label must fit its control.
        for (label, ctl) in [
            ("viewer-position", "viewer-timecode"),
            ("viewer-ab-label", "viewer-ab-loop"),
            ("viewer-speed-label", "viewer-speed"),
        ] {
            let (Some(([lx, ly, lw, lh], _)), Some(([cx, cy, cw, ch], _))) =
                (rt.presented(label), rt.presented(ctl))
            else {
                continue;
            };
            assert!(
                lx >= cx - 0.5
                    && ly >= cy - 0.5
                    && lx + lw <= cx + cw + 0.5
                    && ly + lh <= cy + ch + 0.5,
                "{what}: {label} ({lx}, {ly}, {lw}, {lh}) spills out of {ctl} ({cx}, {cy}, {cw}, {ch})"
            );
        }
        drawn
    }

    fn long_clip_state(width: u32, height: u32) -> DesktopState {
        let mut state = video_state();
        let mut item = summary(4, MediaKind::Video, Some(3_725_000));
        item.width = width;
        item.height = height;
        let mut items: Vec<ItemSummary> = (0..12)
            .map(|i| summary(i, MediaKind::Image, None))
            .collect();
        items[4] = item;
        state.set_window_items(items);
        state.selected_item = Some(ItemId(4));
        state
    }

    #[test]
    fn transport_dock_stays_inside_the_stage_at_every_size() {
        // Landscape 16:9 at 1440×900: the full dock.
        let mut rt = Runtime::new(
            long_clip_state(1920, 1080),
            view,
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        reset_playback_sessions();
        rt.invalidate();
        rt.frame(0.0);
        with_playback(ItemId(4), 3_725_000, |p| {
            p.scrub_to(3_600_000);
        });
        cycle_active_video_ab_loop(&mut rt.state);
        with_playback(ItemId(4), 3_725_000, |p| {
            p.scrub_to(3_700_000);
        });
        cycle_active_video_ab_loop(&mut rt.state);
        rt.invalidate();
        rt.frame(0.0);
        let full = assert_dock_inside_stage(&rt, "1440x900 16:9 with h:mm:ss A–B");
        assert!(full >= 19, "a wide stage shows the whole dock ({full})");
        for key in [
            "viewer-skip-back-5",
            "viewer-ab-loop",
            "viewer-speed-down",
            "viewer-volume-bar",
        ] {
            assert!(rt.presented(key).is_some(), "wide dock shows {key}");
        }
        assert_eq!(
            element(&rt, "viewer-ab-label").text.as_deref(),
            Some("A 1:00:00–1:01:40")
        );

        // Narrow 9:16 portrait clip in the 1440×900 lightbox.
        let mut rt = runtime(video_state());
        cycle_active_video_ab_loop(&mut rt.state);
        rt.invalidate();
        rt.frame(0.0);
        assert_dock_inside_stage(&rt, "1440x900 9:16 portrait");
        assert!(rt.presented("viewer-timecode").is_some());

        // A 1024×720 window with a portrait clip.
        let mut rt = Runtime::new(video_state(), view, (1024.0, 720.0), Env::new(true, 1.0));
        rt.invalidate();
        rt.frame(0.0);
        assert_dock_inside_stage(&rt, "1024x720 portrait");

        // The 380 pt docked pane (compact: no ±5 s), landscape and portrait.
        fn docked(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
            let theme = PhoenixTheme::for_mode(true);
            row()
                .w_full()
                .h_full()
                .child(el().grow(1.0))
                .child(docked_viewer_view_with_width(state, &theme, cx, 380.0))
        }
        for (w, h) in [(1920, 1080), (2160, 3840)] {
            let mut state = long_clip_state(w, h);
            state.viewer_open = false;
            state.viewer_pane_open = true;
            let mut rt = Runtime::new(state, docked, (1440.0, 900.0), Env::new(true, 1.0));
            rt.invalidate();
            rt.frame(0.0);
            assert_dock_inside_stage(&rt, &format!("docked 380pt {w}x{h}"));
            assert!(
                rt.presented("viewer-skip-back-5").is_none(),
                "compact hides ±5s"
            );
            assert_eq!(
                element(&rt, "viewer-video-fullscreen").label.as_deref(),
                Some("Open full viewer")
            );
        }

        // The layout itself never exceeds the row it is given.
        for two in [false, true] {
            for inner in [40.0, 120.0, 192.0, 260.0, 340.0, 368.0, 520.0, 900.0] {
                let layout = dock_layout(inner, false, 81.0, 99.0, two);
                let used = layout.needed_w(81.0, 99.0);
                assert!(
                    used <= inner.max(168.0) + 0.5,
                    "inner {inner} two {two}: {used}"
                );
                assert!(
                    layout.left.contains(&DockCtl::Play)
                        && layout.right.contains(&DockCtl::External)
                        && layout.right.contains(&DockCtl::Mute)
                        && layout.right.contains(&DockCtl::Fullscreen)
                );
            }
        }
        // A portrait-width row keeps the headline features on two rows.
        let portrait = dock_layout(368.0, false, 81.0, 89.0, true);
        assert!(portrait.two_rows);
        for ctl in [
            DockCtl::AbLoop,
            DockCtl::Speed,
            DockCtl::Captions,
            DockCtl::More,
            DockCtl::Loop,
            DockCtl::FrameFwd,
        ] {
            assert!(
                portrait.left.contains(&ctl) || portrait.right.contains(&ctl),
                "{ctl:?} survives on a 9:16 stage"
            );
        }
        assert!(
            !dock_layout(900.0, false, 81.0, 89.0, true).two_rows,
            "wide stays one row"
        );
    }

    #[test]
    fn dock_presses_never_toggle_stage_playback() {
        // Portrait (two-row dock) and landscape (one wide row) stages.
        for state in [video_state(), long_clip_state(1920, 1080)] {
            dock_presses_never_toggle_playback_on(state);
        }
    }

    fn dock_presses_never_toggle_playback_on(state: DesktopState) {
        let duration = active_summary(&state).and_then(|it| it.duration_ms);
        let mut rt = runtime(state);
        let playing = || playback_state_for(&summary(4, MediaKind::Video, duration)).playing;
        let mut pressed = 0;
        for key in [
            "viewer-skip-back",
            "viewer-skip-fwd",
            "viewer-skip-back-5",
            "viewer-skip-fwd-5",
            "viewer-step-back",
            "viewer-step-fwd",
            "viewer-ab-loop",
            "viewer-speed",
            "viewer-loop",
            "viewer-mute",
            "viewer-volume-bar",
            "viewer-progress",
            "viewer-timecode",
        ] {
            if rt.presented(key).is_none() {
                continue;
            }
            click(&mut rt, key);
            pressed += 1;
            assert!(!playing(), "pressing {key} must not toggle playback");
        }
        assert!(
            pressed >= 10,
            "most dock controls were exercised ({pressed})"
        );
        // The dock's own padding swallows presses too.
        let ([x, y, _, _], _) = rt.presented("viewer-transport-capsule").expect("dock");
        rt.pointer_down(x + 3.0, y + 3.0);
        rt.pointer_up(x + 3.0, y + 3.0);
        rt.invalidate();
        rt.frame(0.0);
        assert!(!playing(), "dock padding swallows presses");

        // Pressing the picture while a menu is open only closes the menu; with none open it plays.
        player_ui::reset();
        let ([x, y, w, h], _) = rt.presented("viewer-video-stage").expect("stage");
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            !playing(),
            "a single click waits to see whether it becomes a double click"
        );
        let later = rt.state.viewer_clock_s + 1.0;
        assert!(poll_player_extras(&mut rt.state, later));
        rt.invalidate();
        rt.frame(0.0);
        assert!(playing(), "the stage hit layer toggles playback");
    }

    #[test]
    fn the_player_menus_and_overlays_render_and_the_speed_menu_sets_the_rate() {
        let mut rt = runtime(video_state());
        for (which, key) in [
            ("help", "viewer-help"),
            ("stats", "viewer-stats"),
            ("speed", "viewer-player-menu"),
            ("more", "viewer-player-menu"),
            ("captions", "viewer-player-menu"),
            ("subtitles", "viewer-subtitle"),
        ] {
            player_ui::scene(&rt.state, which);
            rt.invalidate();
            rt.frame(0.0);
            assert!(rt.presented(key).is_some(), "{which}: {key}");
        }
        // The seek-bar bubble follows the pointer.
        assert!(
            rt.presented("viewer-seek-preview").is_some(),
            "subtitles scene hovers the seek bar"
        );
        // Choosing a speed from the menu applies it and closes the menu.
        player_ui::scene(&rt.state, "speed");
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "viewer-speed-2");
        assert!(
            (rt.state.prefs.video_rate - 2.0).abs() < 0.001,
            "rate {}",
            rt.state.prefs.video_rate
        );
        assert!(
            rt.presented("viewer-player-menu").is_none(),
            "the menu closes after a choice"
        );
        player_ui::reset();
    }

    #[test]
    fn seek_preview_shows_hint_and_one_time_toast_when_decoder_is_unavailable() {
        let mut s = video_state();
        let id = active_summary(&s)
            .expect("video_state has active viewer item")
            .id;
        s.scrub = crate::video_scrub::ScrubHub::with_extractor(Arc::new(|_| {
            Err(crate::video_scrub::ExtractError::Unavailable)
        }));
        let mut rt = runtime(s);
        player_ui::set_hover(id, 100.0, 200.0);
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            rt.presented("viewer-seek-preview").is_some(),
            "seek-bar hover bubble renders"
        );
        assert!(
            rt.presented("viewer-seek-preview-hint").is_none(),
            "no hint before decoder is marked unavailable"
        );

        rt.state
            .scrub
            .viewer_open(id, Some(std::path::Path::new("clip.mp4")), 60_000);
        wait_until(|| rt.state.scrub.is_unavailable());
        assert!(rt.state.flush_scrub_unavailable_toast());
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some(crate::video_scrub::MISSING_FFMPEG_TOAST)
        );
        // Second flush does not re-fire the toast.
        assert!(!rt.state.flush_scrub_unavailable_toast());

        rt.invalidate();
        rt.frame(0.0);
        assert!(
            rt.presented("viewer-seek-preview-hint").is_some(),
            "seek-bar bubble shows missing-ffmpeg hint when scrub decoder is unavailable"
        );
        player_ui::reset();
    }

    #[test]
    fn the_funscript_panel_heatmap_graph_and_offset_controls_work() {
        let mut s = video_state();
        let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut s,
            &[crate::funscript::PLUGIN_ID],
        );
        let mut rt = runtime(s);
        assert!(
            rt.presented("viewer-funscript").is_some(),
            "the plugin's dock button shows while it is installed and on"
        );
        assert!(
            rt.presented("funscript-graph").is_none(),
            "no script, no graph"
        );
        crate::funscript::scene(&rt.state);
        rt.invalidate();
        rt.frame(0.0);
        assert!(rt.presented("funscript-panel").is_some());
        assert!(rt.presented("funscript-graph").is_some());
        assert!(
            rt.presented("funscript-heat-0").is_some(),
            "the heat strip is drawn on the seek bar"
        );
        let offset = || crate::funscript::with_session(|s| s.active.as_ref().map(|a| a.offset_ms));
        assert_eq!(offset(), Some(-120));
        click(&mut rt, "funscript-offset-p100");
        assert_eq!(offset(), Some(-20));
        click(&mut rt, "funscript-offset-reset");
        assert_eq!(offset(), Some(0));
        click(&mut rt, "funscript-invert");
        assert_eq!(
            crate::funscript::with_session(|s| s.active.as_ref().map(|a| a.user_invert)),
            Some(true)
        );
        // The plugin off removes the button and everything it draws.
        crate::plugins::set_plugin_enabled(&mut rt.state, crate::funscript::PLUGIN_ID, false);
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(!crate::funscript::enabled(&rt.state));
        assert!(rt.presented("viewer-funscript").is_none());
        assert!(rt.presented("funscript-panel").is_none());
        crate::funscript::with_session(|s| *s = crate::funscript::Session::default());
    }

    #[test]
    fn dragging_the_playhead_follows_the_pointer_and_lands_on_release() {
        let mut rt = runtime(video_state());
        let ([x, y, w, h], _) = rt.presented("viewer-progress").expect("timeline");
        let cy = y + h / 2.0;
        rt.pointer_down(x + 2.0, cy);
        rt.pointer_move(x + w * 0.3, cy);
        rt.pointer_move(x + w * 0.5, cy);
        rt.invalidate();
        rt.frame(0.0);
        let (_, f) = SCRUB_DRAG
            .with(Cell::get)
            .expect("drag target held while scrubbing");
        assert!((f - 0.5).abs() < 0.02, "the knob follows the pointer ({f})");
        let ([tx, _, tw, _], _) = rt.presented("viewer-progress-thumb").expect("thumb");
        assert!(
            ((tx + tw / 2.0) - (x + w * 0.5)).abs() < 3.0,
            "thumb sits under the pointer"
        );
        rt.pointer_up(x + w * 0.5, cy);
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            SCRUB_DRAG.with(Cell::get).is_none(),
            "release clears the drag target"
        );
        let pos = fallback_pos();
        assert!(
            (29_000..=31_000).contains(&pos),
            "landed at half of 60s, got {pos}"
        );
    }

    // ---- loupe: Z trigger, cursor memory, live (zero-rebuild) placement ----

    fn z_key() -> rune::KeyEvent {
        rune::KeyEvent {
            key: rune::Key::Text("z".to_string()),
            mods: rune::Mods::default(),
        }
    }

    fn center_of(rect: [f32; 4]) -> (f32, f32) {
        (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
    }

    fn assert_lens_centred_at(rt: &Runtime<DesktopState>, at: (f32, f32), what: &str) {
        let lens = rt
            .presented("viewer-loupe-lens")
            .unwrap_or_else(|| panic!("{what}: lens is presented"))
            .0;
        let (cx, cy) = center_of(lens);
        assert!(
            (cx - at.0).abs() < 1.0 && (cy - at.1).abs() < 1.0,
            "{what}: lens centre ({cx}, {cy}) sits on ({}, {})",
            at.0,
            at.1
        );
    }

    fn docked(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        let theme = PhoenixTheme::for_mode(true);
        row()
            .w_full()
            .h_full()
            .child(el().grow(1.0))
            .child(docked_viewer_view_with_width(state, &theme, cx, 480.0))
    }

    fn detached(state: &DesktopState, cx: &mut Cx<DesktopState>) -> El {
        detached_viewer_view(state, cx)
    }

    #[test]
    fn loupe_placement_centres_the_lens_and_maps_the_cursor_pixel() {
        let geom = LoupeGeom {
            stage: (1000.0, 600.0),
            origin: (0.0, 0.0),
            img: (200.0, 0.0, 600.0, 600.0),
            lens: 220.0,
            mag: 2.0,
        };
        let mid = geom.place((0.5, 0.5));
        assert!(mid.visible);
        assert_eq!(mid.lens, [390.0, 190.0], "lens centred on the cursor");
        // The photo pixel under the cursor (u = v = 0.5) lands under the reticle.
        assert_eq!(mid.pixels, [110.0 - 0.5 * 1200.0, 110.0 - 0.5 * 1200.0]);

        // Top-left photo corner: pixel (0, 0) under the reticle, lens clamped inside the stage.
        let corner = geom.place((0.2, 0.0));
        assert!(corner.visible);
        assert_eq!(corner.pixels, [110.0, 110.0]);
        assert_eq!(corner.lens, [90.0, LOUPE_EDGE_GAP]);

        // Far edges clamp the lens 4 pt inside the stage.
        let far = geom.place((1.0, 1.0));
        assert_eq!(far.lens, [1000.0 - 220.0 - 4.0, 600.0 - 220.0 - 4.0]);
        assert!(!far.visible, "well past the photo the lens hides");

        // Out-of-range input is clamped, never NaN.
        let wild = geom.place((-3.0, 9.0));
        assert!(
            wild.lens
                .iter()
                .chain(wild.pixels.iter())
                .all(|v| v.is_finite())
        );

        // The pane's padded stage shifts only the lens, not the photo maths.
        let padded = LoupeGeom {
            origin: (8.0, 8.0),
            ..geom
        };
        let p = padded.place((0.5, 0.5));
        assert_eq!(p.lens, [398.0, 198.0]);
        assert_eq!(p.pixels, mid.pixels);
        // A stage element 8 pt wider than estimated centres the photo 4 pt further right.
        let wider = geom.fitted_to(1008.0, 600.0);
        assert_eq!(wider.stage, (1008.0, 600.0));
        assert_eq!(wider.img.0, 204.0);
        assert_eq!(wider.place((0.5, 0.5)).pixels, mid.pixels);

        // Doubling the magnification doubles the pan of the magnified layer.
        let zoomed = LoupeGeom { mag: 4.0, ..geom }.place((0.5, 0.5));
        assert_eq!(zoomed.pixels, [110.0 - 1200.0, 110.0 - 1200.0]);
    }

    #[test]
    fn loupe_opens_at_the_stage_centre_before_the_cursor_is_seen() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_loupe_active = true;
        let mut rt = runtime(state);
        // The first layout report re-bases the lens on the real stage size, live only.
        rt.frame(0.016);
        assert!(loupe_cursor(ViewerSurface::Lightbox).is_none());
        let stage = element(&rt, "viewer-media-stage").rect;
        assert_lens_centred_at(&rt, center_of(stage), "unseen cursor");
        let (_, _, opacity) = loupe_live_values(ViewerSurface::Lightbox);
        assert_eq!(opacity, 1.0);
    }

    #[test]
    fn z_opens_the_lightbox_loupe_under_the_last_cursor_without_another_move() {
        let mut rt = runtime(viewer_state(MediaKind::Image));
        rt.on_key = Some(crate::on_key);
        let stage = element(&rt, "viewer-media-stage").rect;
        let at = (
            stage[0] + stage[2] * 0.5 + 20.0,
            stage[1] + stage[3] * 0.5 + 40.0,
        );
        rt.pointer_move(at.0, at.1);
        rt.frame(0.0);
        assert!(!rt.state.viewer_loupe_active);
        assert!(
            loupe_cursor(ViewerSurface::Lightbox).is_some(),
            "the cursor is tracked with the loupe off"
        );
        assert!(rt.presented("viewer-loupe-lens").is_none());

        rt.key(z_key());
        rt.frame(0.0);
        assert!(rt.state.viewer_loupe_active, "Z turns the loupe on");
        assert_lens_centred_at(&rt, at, "Z with no further move");

        rt.key(z_key());
        rt.frame(0.0);
        assert!(!rt.state.viewer_loupe_active, "Z turns it off again");
        assert!(!shown(&rt, "viewer-loupe-lens"));
    }

    #[test]
    fn loupe_follows_pointer_moves_through_live_values_with_zero_commits() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_loupe_active = true;
        let mut rt = runtime(state);
        let stage = element(&rt, "viewer-media-stage").rect;
        let (cx, cy) = center_of(stage);
        rt.pointer_move(cx, cy);
        rt.frame(0.016);
        rt.check_live_only(false);
        let commits = rt.stats.commits;
        let mut last_pixels = loupe_live_values(ViewerSurface::Lightbox).1;
        // Small steps keep the cursor inside the lens the whole time: it must never steal the
        // stage's pointer moves.
        for step in 1..=6 {
            let at = (cx + step as f32 * 12.0, cy + step as f32 * 7.0);
            rt.pointer_move(at.0, at.1);
            rt.frame(0.016);
            assert_lens_centred_at(&rt, at, &format!("step {step}"));
            let (_, pixels, opacity) = loupe_live_values(ViewerSurface::Lightbox);
            assert_eq!(opacity, 1.0);
            assert!(
                pixels[0] < last_pixels[0] && pixels[1] < last_pixels[1],
                "the magnified photo pans against the cursor: {pixels:?} after {last_pixels:?}"
            );
            last_pixels = pixels;
        }
        assert_eq!(rt.stats.commits, commits, "pointer moves rebuild nothing");
        assert!(rt.state.viewer_loupe_active);
    }

    #[test]
    fn z_toggles_the_loupe_in_the_docked_viewer_pane() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_open = false;
        state.viewer_pane_open = true;
        let mut rt = Runtime::new(state, docked, (1440.0, 900.0), Env::new(true, 1.0));
        rt.on_key = Some(crate::on_key);
        rt.frame(0.0);
        let stage = element(&rt, "viewer-pane-stage").rect;
        let at = (stage[0] + stage[2] * 0.5, stage[1] + stage[3] * 0.5 + 30.0);
        rt.pointer_move(at.0, at.1);
        rt.frame(0.0);

        rt.key(z_key());
        rt.frame(0.0);
        assert!(
            rt.state.viewer_loupe_active,
            "Z works with only the pane open"
        );
        assert_lens_centred_at(&rt, at, "pane");

        rt.check_live_only(false);
        let commits = rt.stats.commits;
        for step in 1..=4 {
            let to = (at.0 + step as f32 * 9.0, at.1 - step as f32 * 6.0);
            rt.pointer_move(to.0, to.1);
            rt.frame(0.016);
            assert_lens_centred_at(&rt, to, &format!("pane step {step}"));
        }
        assert_eq!(
            rt.stats.commits, commits,
            "pane pointer moves rebuild nothing"
        );

        rt.key(z_key());
        rt.frame(0.0);
        assert!(!rt.state.viewer_loupe_active);
    }

    #[test]
    fn z_toggles_the_loupe_in_the_detached_viewer_window() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_open = false;
        state.viewer_detached = true;
        let mut rt = Runtime::new(state, detached, (1200.0, 800.0), Env::new(true, 1.0));
        rt.on_key = Some(detached_viewer_on_key);
        rt.frame(0.0);
        rt.key(z_key());
        rt.frame(0.0);
        assert!(
            rt.state.viewer_loupe_active,
            "Z works in the detached window"
        );
        let stage = element(&rt, "viewer-media-stage").rect;
        assert_lens_centred_at(&rt, center_of(stage), "detached, unseen cursor");
        rt.key(z_key());
        rt.frame(0.0);
        assert!(!rt.state.viewer_loupe_active);
    }

    #[test]
    fn z_over_a_video_explains_instead_of_silently_doing_nothing() {
        let mut rt = runtime(video_state());
        rt.on_key = Some(crate::on_key);
        rt.key(z_key());
        rt.frame(0.0);
        assert!(!rt.state.viewer_loupe_active);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("not available")),
            "a toast says why: {:?}",
            rt.state.status_toast
        );
        // Turning an already-on loupe off still works over a video.
        rt.state.viewer_loupe_active = true;
        assert!(toggle_loupe(&mut rt.state));
        assert!(!rt.state.viewer_loupe_active);
    }

    #[test]
    fn leaving_the_stage_hides_the_lens_until_the_pointer_returns() {
        let mut state = viewer_state(MediaKind::Image);
        state.viewer_loupe_active = true;
        let mut rt = runtime(state);
        let stage = element(&rt, "viewer-media-stage").rect;
        let (cx, cy) = center_of(stage);
        rt.pointer_move(cx, cy);
        rt.frame(0.016);
        assert_eq!(loupe_live_values(ViewerSurface::Lightbox).2, 1.0);
        rt.pointer_move(2.0, 2.0);
        rt.frame(0.016);
        assert_eq!(
            loupe_live_values(ViewerSurface::Lightbox).2,
            0.0,
            "hidden off-stage"
        );
        rt.pointer_move(cx, cy);
        rt.frame(0.016);
        assert_eq!(
            loupe_live_values(ViewerSurface::Lightbox).2,
            1.0,
            "back over the photo"
        );
    }

    #[test]
    fn an_evicted_pdf_render_cannot_replace_a_retry_or_repopulate_the_cache() {
        let mut cache = PdfDecodeCache::default();
        let key = (PathBuf::from("sample.pdf"), 1);
        let old = Arc::new(());
        let retry = Arc::new(());
        cache
            .pages
            .insert(key.clone(), PdfPageState::Loading(old.clone()));
        cache.order.push_back(key.clone());
        cache.remove_page(&key);
        assert!(!cache.finish_page(&key, &old, PdfPageState::Failed));
        assert!(cache.pages.is_empty() && cache.order.is_empty());

        cache
            .pages
            .insert(key.clone(), PdfPageState::Loading(retry.clone()));
        assert!(!cache.finish_page(&key, &old, PdfPageState::Failed));
        let pixel = Pixels::from_rgba(1, 1, vec![0, 0, 0, 255]);
        assert!(cache.finish_page(&key, &retry, PdfPageState::Ready(pixel)));
        assert!(!cache.finish_page(&key, &old, PdfPageState::Failed));
        assert!(matches!(
            cache.pages.get(&key),
            Some(PdfPageState::Ready(_))
        ));
    }

    #[test]
    fn failed_and_loading_pdf_pages_keep_nav_and_retry_recovers_to_loading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sample.pdf");
        std::fs::write(&path, b"%PDF-1.4\n%%EOF\n").expect("write dummy pdf");

        let woken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut state = file_state(MediaKind::Other, "pdf", &path);
        let woken_cb = std::sync::Arc::clone(&woken);
        state.waker = Some(std::sync::Arc::new(move || {
            woken_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        {
            let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.counts.insert(path.clone(), Some(3));
            cache
                .pages
                .insert((path.clone(), 1), PdfPageState::Loading(Arc::new(())));
        }

        // Loading state on a multi-page PDF keeps navigation visible even before any page is ready.
        let mut rt = runtime(state);
        assert!(
            rt.presented("viewer-pdf-loading").is_some(),
            "loading pill is shown"
        );
        assert!(
            rt.presented("viewer-pdf-nav").is_some(),
            "multi-page nav stays visible while Loading"
        );

        // Failed state renders both the Retry button and multi-page navigation.
        {
            let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.pages.insert((path.clone(), 1), PdfPageState::Failed);
        }
        rt.invalidate();
        rt.frame(0.0);
        assert!(
            rt.presented("viewer-pdf-retry").is_some(),
            "failed page renders viewer-pdf-retry"
        );
        assert!(
            rt.presented("viewer-pdf-nav").is_some(),
            "failed page keeps viewer-pdf-nav"
        );

        // Clicking viewer-pdf-retry invokes retry_pdf_page via the UI press queue and transitions
        // page 1 back to Loading (waking the UI once the fresh background render settles).
        let before_wakes = woken.load(std::sync::atomic::Ordering::SeqCst);
        click(&mut rt, "viewer-pdf-retry");
        let after_retry = PDF_PREVIEW.with(|slot| {
            slot.borrow()
                .as_ref()
                .and_then(|s| s.pages.get(&1).cloned())
        });
        assert!(
            matches!(after_retry, Some(PdfPageState::Loading(_)))
                || rt.presented("viewer-pdf-loading").is_some()
                || woken.load(std::sync::atomic::Ordering::SeqCst) > before_wakes,
            "clicking viewer-pdf-retry must transition page back to Loading and re-trigger render"
        );

        // When page count previously failed (cached as None), retry evicts it so count can recover.
        {
            let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.counts.insert(path.clone(), None);
            cache.pages.insert((path.clone(), 1), PdfPageState::Failed);
        }
        PDF_PREVIEW.with(|slot| {
            if let Some(sess) = slot.borrow_mut().as_mut() {
                sess.page_count = None;
                sess.count_loaded = true;
                sess.pages.insert(1, PdfPageState::Failed);
            }
        });
        retry_pdf_page(&rt.state);
        assert!(
            !pdf_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .counts
                .contains_key(&path),
            "cached None count is evicted on retry"
        );
        let (count_loaded, page_state) = PDF_PREVIEW.with(|slot| {
            let guard = slot.borrow();
            let sess = guard.as_ref().expect("pdf session");
            (sess.count_loaded, sess.pages.get(&1).cloned())
        });
        assert!(!count_loaded, "count_loaded resets so next sync re-probes");
        assert!(matches!(page_state, Some(PdfPageState::Loading(_))));

        PDF_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        let mut cache = pdf_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.counts.remove(&path);
        cache.remove_page(&(path, 1));
    }

    #[test]
    fn loupe_and_animated_stage_share_grayscale_frame_consistently() {
        let _guard = edit::global_grayscale_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        edit::clear_grayscale_cache();
        // Seed an animated item with 2 distinct color frames in ANIM_SESSION.
        let frame0 = Pixels::from_rgba(4, 4, [255, 0, 0, 255].repeat(16));
        let frame1 = Pixels::from_rgba(4, 4, [0, 255, 0, 255].repeat(16));
        let mut item = summary(77, MediaKind::AnimatedImage, None);
        item.ext = "gif".into();
        item.width = 4;
        item.height = 4;

        let mut state = DesktopState::default();
        state.set_window_items(vec![item.clone()]);
        state.viewer_open = true;
        state.viewer_loupe_active = true;
        state.select_single(ItemId(77));
        state.viewer_edit.grayscale = true;

        ANIM_SESSION.with(|slot| {
            *slot.borrow_mut() = Some(AnimatedSession {
                item_id: ItemId(77),
                path: PathBuf::from("loop.gif"),
                edit: phoenix_core::ItemEdit::default(),
                load: AnimLoadState::Ready {
                    frames: Arc::new(vec![(frame0.clone(), 80), (frame1.clone(), 80)]),
                    truncated: false,
                },
                frame_idx: 0,
                playing: true,
                last_step_s: 0.0,
                needs_paint: false,
            });
        });

        // Frame 0: loupe uses the active animated frame and produces the exact same Rec.709
        // grayscale pixels as the main animated stage.
        let loupe_src0 = active_loupe_pixels(&state, &item).expect("loupe frame 0");
        let loupe_gray0 = edit::display_pixels(&state, &loupe_src0);
        let stage_gray0 = edit::display_pixels(&state, &frame0);
        assert_eq!(
            loupe_gray0.to_rgba(),
            stage_gray0.to_rgba(),
            "loupe and stage must display identical Rec.709 grayscale for frame 0"
        );
        let px0 = loupe_gray0
            .with_rgba(|_, _, d| [d[0], d[1], d[2], d[3]])
            .unwrap();
        assert_eq!(px0, [54, 54, 54, 255]);

        // Step to frame 1: loupe immediately follows frame 1 in grayscale too.
        step_animated_frame(1);
        let loupe_src1 = active_loupe_pixels(&state, &item).expect("loupe frame 1");
        let loupe_gray1 = edit::display_pixels(&state, &loupe_src1);
        let stage_gray1 = edit::display_pixels(&state, &frame1);
        assert_eq!(
            loupe_gray1.to_rgba(),
            stage_gray1.to_rgba(),
            "loupe and stage must display identical Rec.709 grayscale for frame 1"
        );
        let px1 = loupe_gray1
            .with_rgba(|_, _, d| [d[0], d[1], d[2], d[3]])
            .unwrap();
        assert_eq!(px1, [182, 182, 182, 255]);

        // Turning grayscale off restores original color pixels in both loupe and stage.
        state.viewer_edit.grayscale = false;
        let loupe_color1 = edit::display_pixels(&state, &loupe_src1);
        let color_px1 = loupe_color1
            .with_rgba(|_, _, d| [d[0], d[1], d[2], d[3]])
            .unwrap();
        assert_eq!(color_px1, [0, 255, 0, 255]);

        ANIM_SESSION.with(|slot| *slot.borrow_mut() = None);
    }

    #[test]
    fn viewer_renders_interactive_font_specimen_preview_and_sample_bar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let font_path = dir.path().join("display.ttf");
        // Build a minimal valid TrueType font on disk.
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[4..8].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        head[16..18].copy_from_slice(&0x000Bu16.to_be_bytes());
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
        head[40..42].copy_from_slice(&600i16.to_be_bytes());
        head[42..44].copy_from_slice(&800i16.to_be_bytes());
        head[46..48].copy_from_slice(&8u16.to_be_bytes());
        head[48..50].copy_from_slice(&2i16.to_be_bytes());
        head[50..52].copy_from_slice(&1i16.to_be_bytes());

        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for (xmin, xmax, ymax) in [(50i16, 450i16, 700i16), (60, 540, 720), (60, 460, 520)] {
            loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
            for v in [1i16, xmin, 0, xmax, ymax] {
                glyf.extend_from_slice(&v.to_be_bytes());
            }
            glyf.extend_from_slice(&3u16.to_be_bytes());
            glyf.extend_from_slice(&0u16.to_be_bytes());
            glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            for v in [xmin, 0, xmax - xmin, 0, 0, ymax, 0, -ymax] {
                glyf.extend_from_slice(&v.to_be_bytes());
            }
            while glyf.len() % 4 != 0 {
                glyf.push(0);
            }
        }
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());

        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
        hhea[10..12].copy_from_slice(&620u16.to_be_bytes());
        hhea[16..18].copy_from_slice(&540i16.to_be_bytes());
        hhea[18..20].copy_from_slice(&1i16.to_be_bytes());
        hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

        let mut maxp = vec![0u8; 32];
        maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&3u16.to_be_bytes());

        let mut hmtx = Vec::new();
        for _ in 0..3 {
            hmtx.extend_from_slice(&620u16.to_be_bytes());
            hmtx.extend_from_slice(&50i16.to_be_bytes());
        }

        let mut cmap = Vec::new();
        for v in [0u16, 1, 3, 1] {
            cmap.extend_from_slice(&v.to_be_bytes());
        }
        cmap.extend_from_slice(&12u32.to_be_bytes());
        for v in [
            4u16,
            40,
            0,
            6,
            4,
            1,
            2,
            b'A' as u16,
            b'a' as u16,
            0xFFFF,
            0,
            b'A' as u16,
            b'a' as u16,
            0xFFFF,
        ] {
            cmap.extend_from_slice(&v.to_be_bytes());
        }
        for v in [
            (1u16.wrapping_sub(b'A' as u16)) as i16,
            (2u16.wrapping_sub(b'a' as u16)) as i16,
            1i16,
        ] {
            cmap.extend_from_slice(&v.to_be_bytes());
        }
        for _ in 0..3 {
            cmap.extend_from_slice(&0u16.to_be_bytes());
        }

        let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];
        tables.sort_by_key(|(t, _)| *t);
        let mut ttf = Vec::new();
        ttf.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        ttf.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        ttf.extend_from_slice(&64u16.to_be_bytes());
        ttf.extend_from_slice(&2u16.to_be_bytes());
        ttf.extend_from_slice(&(tables.len() as u16 * 16 - 64).to_be_bytes());
        let mut off = 12 + tables.len() * 16;
        let mut blobs = Vec::new();
        for (tag, mut data) in tables {
            let len = data.len() as u32;
            while data.len() % 4 != 0 {
                data.push(0);
            }
            ttf.extend_from_slice(&tag);
            ttf.extend_from_slice(&0u32.to_be_bytes());
            ttf.extend_from_slice(&(off as u32).to_be_bytes());
            ttf.extend_from_slice(&len.to_be_bytes());
            off += data.len();
            blobs.push(data);
        }
        for b in blobs {
            ttf.extend_from_slice(&b);
        }
        std::fs::write(&font_path, &ttf).expect("write ttf");

        let state = file_state(MediaKind::Other, "ttf", &font_path);
        let mut rt = runtime(state);
        rt.frame(0.0);

        assert!(
            rt.presented("viewer-font-specimen").is_some(),
            "font viewer must render live specimen pixels"
        );
        assert!(
            rt.presented("viewer-font-sample-bar").is_some(),
            "font viewer must show interactive sample bar"
        );
        assert!(
            rt.presented("viewer-font-sample-input").is_some(),
            "font viewer must show custom sample text input"
        );
        let details = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("viewer-file-details"))
            .and_then(|e| e.text)
            .unwrap_or_default();
        assert!(
            details.contains("Font"),
            "details should label Font: {details}"
        );

        // Clear cache and verify async background worker + completion epoch polling + cache clear.
        clear_font_preview_cache();
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w_flag = Arc::clone(&woken);
        let mut async_state = file_state(MediaKind::Other, "ttf", &font_path);
        async_state.waker = Some(Arc::new(move || {
            w_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        let _ = async_state.poll_font_preview_epoch();
        let active = active_summary(&async_state).cloned();
        sync_font_preview(&async_state, active.as_ref());
        // Wait briefly for the single background worker to finish both metadata & specimen render.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !woken.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            woken.load(std::sync::atomic::Ordering::SeqCst),
            "background font specimen worker must invoke waker on completion"
        );
        assert!(
            async_state.poll_font_preview_epoch(),
            "poll_font_preview_epoch must observe completed background render"
        );
        assert!(
            !async_state.poll_font_preview_epoch(),
            "poll_font_preview_epoch must return false once drained"
        );

        // New sample text keeps the last specimen on screen until its own render lands.
        let shows_specimen = || {
            FONT_PREVIEW.with(|slot| {
                matches!(
                    slot.borrow().as_ref().map(|s| &s.render),
                    Some(PreviewRenderState::Ready(_))
                )
            })
        };
        sync_font_preview(&async_state, active.as_ref());
        assert!(shows_specimen());
        async_state.viewer_font_sample_edit = TextEdit::new("Aa");
        sync_font_preview(&async_state, active.as_ref());
        assert!(shows_specimen());
        clear_font_preview_cache();
    }

    #[test]
    fn url_bookmark_viewer_renders_preview_and_safe_browser_launch() {
        crate::bookmark_preview::clear_cache();
        let dir =
            std::env::temp_dir().join(format!("suzaku-bookmark-viewer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let valid_path = dir.join("rust.url");
        std::fs::write(
            &valid_path,
            "[InternetShortcut]\r\nURL=https://rust-lang.org/learn\r\n",
        )
        .expect("write valid bookmark");

        // Valid bookmark renders card, domain, URL, and Open in Browser button — even in Read-Only Mode.
        let mut state = file_state(MediaKind::Other, "url", &valid_path);
        state.prefs.read_only_mode = true;
        let mut rt = runtime(state);
        assert!(rt.presented("viewer-bookmark-card").is_some());
        assert_eq!(
            element(&rt, "viewer-bookmark-domain").text.as_deref(),
            Some("rust-lang.org")
        );
        assert_eq!(
            element(&rt, "viewer-bookmark-url").text.as_deref(),
            Some("https://rust-lang.org/learn")
        );
        assert_eq!(
            element(&rt, "viewer-open-player").label.as_deref(),
            Some("Open in Browser")
        );
        assert_eq!(
            element(&rt, "viewer-open-external").label.as_deref(),
            Some("Open in Browser")
        );
        // Ctrl+Enter must NOT launch; plain Enter in handle_viewer_key launches the bookmark.
        rt.state.status_toast = None;
        rt.update(|s, tx| {
            let ctrl_enter = rune::KeyEvent {
                key: rune::Key::Enter,
                mods: rune::Mods {
                    ctrl: true,
                    ..rune::Mods::default()
                },
            };
            assert!(
                !handle_viewer_key(s, &ctrl_enter, tx),
                "Ctrl+Enter must not launch bookmark"
            );
            let plain_enter = rune::KeyEvent {
                key: rune::Key::Enter,
                mods: rune::Mods::default(),
            };
            assert!(
                handle_viewer_key(s, &plain_enter, tx),
                "plain Enter in viewer must launch bookmark"
            );
        });
        assert!(rt.take_path_requests().is_empty());
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .contains("rust-lang.org")
        );
        // choose_app defensively refuses `.url` bookmarks.
        rt.state.status_toast = None;
        choose_app(&mut rt.state, ItemId(4));
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .unwrap_or("")
                .contains("Open in Browser"),
            "choose_app must refuse .url bookmarks"
        );
        assert!(
            element(&rt, "viewer-file-details")
                .text
                .as_deref()
                .is_some_and(|t| t.contains("URL · Web Bookmark · rust-lang.org")),
            "details: {:?}",
            element(&rt, "viewer-file-details").text
        );

        click(&mut rt, "viewer-open-player");
        assert!(
            rt.take_path_requests().is_empty(),
            "bookmarks must never launch via raw OS open_path"
        );
        let toast = rt.state.status_toast.as_deref().unwrap_or("");
        assert!(
            toast.contains("rust-lang.org"),
            "Read-Only Mode must allow launching a valid bookmark, got toast: {toast:?}"
        );
        assert!(
            !toast.to_ascii_lowercase().contains("read-only"),
            "Read-Only Mode must not block browser launch: {toast:?}"
        );

        // Disallowed schemes (file:// and javascript:) surface a clear warning and never launch.
        for (file_name, bad_url, scheme) in [
            ("local.url", "file:///etc/passwd", "file"),
            ("xss.url", "javascript:alert(1)", "javascript"),
        ] {
            crate::bookmark_preview::clear_cache();
            let bad_path = dir.join(file_name);
            std::fs::write(
                &bad_path,
                format!("[InternetShortcut]\r\nURL={bad_url}\r\n"),
            )
            .expect("write bad bookmark");
            let mut rt = runtime(file_state(MediaKind::Other, "url", &bad_path));
            assert!(
                rt.presented("viewer-bookmark-warning").is_some(),
                "{bad_url} must show a warning banner"
            );
            click(&mut rt, "viewer-open-player");
            assert!(rt.take_path_requests().is_empty());
            let toast = rt.state.status_toast.as_deref().unwrap_or("");
            assert!(
                toast.contains(scheme) && toast.contains("only http:// and https://"),
                "expected blocked scheme warning for {bad_url}, got {toast:?}"
            );
        }

        // Locked folder privacy: never read or display `.url` contents or allow launching.
        crate::bookmark_preview::clear_cache();
        let mut locked_state = file_state(MediaKind::Other, "url", &valid_path);
        locked_state.folders.push(phoenix_core::Folder {
            id: phoenix_core::FolderId(99),
            eagle_id: None,
            parent_id: None,
            name: "Vault".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 1,
            eagle_extra_json: Some(r#"{"password":"vault-hash"}"#.into()),
        });
        locked_state.patch_item(ItemId(4), |item| {
            item.folders = vec![phoenix_core::FolderId(99)];
        });
        let mut rt = runtime(locked_state);
        assert!(
            rt.presented("viewer-bookmark-locked").is_some(),
            "locked bookmark must show locked placeholder"
        );
        assert!(
            rt.presented("viewer-bookmark-domain").is_none(),
            "locked bookmark must not expose host"
        );
        assert!(
            rt.presented("viewer-bookmark-url").is_none(),
            "locked bookmark must not expose URL"
        );
        click(&mut rt, "viewer-open-player");
        let toast = rt.state.status_toast.as_deref().unwrap_or("");
        assert!(
            toast.to_ascii_lowercase().contains("unlock"),
            "locked bookmark launch must be blocked with unlock prompt, got {toast:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        crate::bookmark_preview::clear_cache();
    }

    #[test]
    fn open_item_external_routes_url_file_to_browser_even_when_store_lacks_url_ext() {
        crate::bookmark_preview::clear_cache();
        let dir = std::env::temp_dir().join(format!(
            "suzaku-open-external-url-guard-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");

        let valid_url = dir.join("site.url");
        std::fs::write(
            &valid_url,
            "[InternetShortcut]\r\nURL=https://rust-lang.org/\r\n",
        )
        .expect("write valid url");
        let evil_url = dir.join("evil.url");
        std::fs::write(
            &evil_url,
            "[InternetShortcut]\r\nURL=file:///etc/passwd\r\n",
        )
        .expect("write evil url");

        // Case 1: item is present in `store` with a non-`url` ext, while `file_action_path`
        // points to a `.url` file on disk (`is_bookmark_item` returns false on the fast RAM check).
        let mut state = file_state(MediaKind::Other, "txt", &valid_url);
        assert!(
            !crate::bookmark_preview::is_bookmark_item(&state, ItemId(4)),
            "precondition: fast in-RAM is_bookmark_item returns false for non-url ext"
        );
        let mut rt = runtime(state.clone());
        let mut tx = Tx::default();
        open_item_external(&mut rt.state, &mut tx, ItemId(4));
        assert!(
            rt.take_path_requests().is_empty(),
            "open_item_external must NEVER pass a .url file to tx.open_path"
        );
        let toast = rt.state.status_toast.as_deref().unwrap_or("");
        assert!(
            toast.contains("rust-lang.org"),
            "expected safe browser launch toast, got {toast:?}"
        );

        // Case 2: item is completely absent from `store` and `selected_item_detail`, with a
        // malicious `file://` `.url` file resolved through `file_action_path`.
        state.item_media_paths.insert(ItemId(99), (evil_url, 0));
        let mut rt2 = runtime(state);
        let mut tx2 = Tx::default();
        open_item_external(&mut rt2.state, &mut tx2, ItemId(99));
        assert!(
            rt2.take_path_requests().is_empty(),
            "open_item_external must NEVER pass an unvalidated .url file to tx.open_path"
        );
        let toast2 = rt2.state.status_toast.as_deref().unwrap_or("");
        assert!(
            toast2.contains("file") && toast2.contains("only http:// and https://"),
            "expected blocked scheme error toast, got {toast2:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        crate::bookmark_preview::clear_cache();
    }

    #[test]
    fn viewer_renders_3d_model_preview_controls_and_clears_cache() {
        clear_model3d_preview_cache();
        let dir = tempfile::tempdir().expect("dir");
        let obj_path = dir.path().join("cube.obj");
        let obj =
            b"v -1 -1 -1\nv 1 -1 -1\nv 1 1 -1\nv -1 1 -1\nv -1 -1 1\nv 1 -1 1\nv 1 1 1\nv -1 1 1\n\
f 1 2 3 4\nf 5 6 7 8\nf 1 2 6 5\nf 2 6 7 3\nf 4 3 7 8\nf 1 5 8 4\n";
        std::fs::write(&obj_path, obj).expect("write obj");

        let mut state = file_state(MediaKind::Other, "obj", &obj_path);
        state.prefs.read_only_mode = true;
        let mut rt = runtime(state);
        rt.frame(0.0);

        assert!(
            rt.presented("viewer-model3d-preview").is_some(),
            "3D viewer must render live studio preview pixels"
        );
        assert!(
            rt.presented("viewer-model3d-stats").is_some(),
            "3D viewer must display vertex/triangle/format stats badge"
        );
        assert!(
            rt.presented("viewer-model3d-controls").is_some(),
            "3D viewer must display interactive turntable/orbit controls"
        );
        let details = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("viewer-file-details"))
            .and_then(|e| e.text)
            .unwrap_or_default();
        assert!(
            details.contains("3D Model")
                && details.contains("8 verts")
                && details.contains("12 tris"),
            "details should label 3D Model with mesh counts: {details}"
        );

        // Orbit, preset, wireframe, and reset buttons mutate camera state cleanly.
        rt.state.orbit_viewer_model3d(30.0, 20.0);
        assert!((rt.state.viewer_model3d_azimuth - 65.0).abs() < 0.01);
        assert!((rt.state.viewer_model3d_elevation - 44.0).abs() < 0.01);
        rt.state.viewer_model3d_wireframe = true;
        rt.frame(0.1);
        assert!(rt.presented("viewer-model3d-preview").is_some());
        rt.state.reset_viewer_model3d_camera();
        assert!(!rt.state.viewer_model3d_wireframe);
        assert!(
            (rt.state.viewer_model3d_azimuth
                - phoenix_media::model3d::CameraView::iso().azimuth_deg)
                .abs()
                < 0.01
        );

        // Verify async background worker + completion epoch + cache clearing on lock/close.
        clear_model3d_preview_cache();
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w_flag = Arc::clone(&woken);
        let mut async_state = file_state(MediaKind::Other, "obj", &obj_path);
        async_state.waker = Some(Arc::new(move || {
            w_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        let _ = async_state.poll_model3d_preview_epoch();
        let active = active_summary(&async_state).cloned();
        sync_model3d_preview(&async_state, active.as_ref());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !woken.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            woken.load(std::sync::atomic::Ordering::SeqCst),
            "background 3D worker must invoke waker on completion"
        );
        assert!(
            async_state.poll_model3d_preview_epoch(),
            "poll_model3d_preview_epoch must observe completed background render"
        );
        assert!(!async_state.poll_model3d_preview_epoch());

        // Engaging app lock clears cached 3D previews and resets camera state.
        async_state.viewer_model3d_wireframe = true;
        async_state.engage_lock_for_tests();
        assert!(!async_state.viewer_model3d_wireframe);
        assert!(
            with_model3d_pipeline(|p| p.shared.state.lock().unwrap().renders.is_empty()),
            "locking must clear cached 3D renders"
        );

        // Closing detached viewer also resets 3D camera state and clears cache.
        async_state.viewer_detached = true;
        async_state.viewer_open = false;
        async_state.viewer_pane_open = false;
        async_state.orbit_viewer_model3d(45.0, 15.0);
        async_state.viewer_model3d_wireframe = true;
        close_detached_viewer(&mut async_state);
        assert!(!async_state.viewer_model3d_wireframe);
        assert!(
            (async_state.viewer_model3d_azimuth
                - phoenix_media::model3d::CameraView::iso().azimuth_deg)
                .abs()
                < 0.01
        );

        // Failed 3D renders respect `MODEL3D_META_MAX_ENTRIES` cap via `apply_meta`.
        with_model3d_pipeline(|p| {
            let mut state = p.shared.state.lock().unwrap();
            for i in 0..(MODEL3D_META_MAX_ENTRIES + 12) {
                let p = dir.path().join(format!("bad_{i}.obj"));
                state.apply_meta(p, MetaUpdate::InsertNoneIfMissing);
            }
            assert!(
                state.meta.len() <= MODEL3D_META_MAX_ENTRIES,
                "failed 3D metadata entries must respect MODEL3D_META_MAX_ENTRIES"
            );
        });
        clear_model3d_preview_cache();
    }

    #[test]
    fn bounded_fifo_cache_evicts_oldest_and_refreshes_on_reinsert() {
        let mut cache = BoundedFifoCache::<&str, usize>::new(2);
        assert!(cache.is_empty());

        cache.insert("a", 1);
        cache.insert("b", 2);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&"a"), Some(&1));
        assert_eq!(cache.get(&"b"), Some(&2));

        // Re-inserting an existing key refreshes its position so the other entry is evicted first.
        cache.insert("a", 10);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&"a"), Some(&10));

        cache.insert("c", 3);
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains_key(&"b"));
        assert_eq!(cache.get(&"a"), Some(&10));
        assert_eq!(cache.get(&"c"), Some(&3));

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn headless_3d_preview_failure_preserves_cached_metadata() {
        clear_model3d_preview_cache();
        let dir = tempfile::tempdir().expect("dir");
        let obj_path = dir.path().join("cube.obj");
        let obj =
            b"v -1 -1 -1\nv 1 -1 -1\nv 1 1 -1\nv -1 1 -1\nv -1 -1 1\nv 1 -1 1\nv 1 1 1\nv -1 1 1\n\
f 1 2 3 4\nf 5 6 7 8\nf 1 2 6 5\nf 2 6 7 3\nf 4 3 7 8\nf 1 5 8 4\n";
        std::fs::write(&obj_path, obj).expect("write obj");

        let mut state = file_state(MediaKind::Other, "obj", &obj_path);
        assert!(state.waker.is_none(), "test expects headless mode");
        let active = active_summary(&state).cloned();

        // First headless render succeeds and caches mesh metadata.
        sync_model3d_preview(&state, active.as_ref());
        MODEL3D_PREVIEW.with(|slot| {
            let session = slot.borrow();
            let session = session.as_ref().expect("3D preview session");
            assert!(matches!(session.render, PreviewRenderState::Ready(_)));
            let meta = session.meta.as_ref().expect("cached 3D metadata");
            assert_eq!(meta.vertex_count, 8);
            assert_eq!(meta.triangle_count, 12);
        });

        // Corrupt the file and orbit to an uncached camera angle so the headless render fails.
        std::fs::write(&obj_path, b"").expect("corrupt obj");
        state.orbit_viewer_model3d(30.0, 15.0);
        sync_model3d_preview(&state, active.as_ref());
        MODEL3D_PREVIEW.with(|slot| {
            let session = slot.borrow();
            let session = session.as_ref().expect("3D preview session");
            assert!(matches!(session.render, PreviewRenderState::Failed));
            let meta = session
                .meta
                .as_ref()
                .expect("failed headless render must preserve previously cached metadata");
            assert_eq!(meta.vertex_count, 8);
            assert_eq!(meta.triangle_count, 12);
        });

        // When no metadata was previously cached, a failed headless render records `None`.
        let missing_path = dir.path().join("missing.obj");
        let missing_state = file_state(MediaKind::Other, "obj", &missing_path);
        let missing_active = active_summary(&missing_state).cloned();
        sync_model3d_preview(&missing_state, missing_active.as_ref());
        MODEL3D_PREVIEW.with(|slot| {
            let session = slot.borrow();
            let session = session.as_ref().expect("missing 3D preview session");
            assert!(matches!(session.render, PreviewRenderState::Failed));
            assert!(session.meta.is_none());
        });

        clear_model3d_preview_cache();
    }

    #[test]
    fn player_menu_rows_and_hints_stay_inside_menu_bounds() {
        player_ui::reset();
        let mut rt = runtime(long_clip_state(1920, 1080));
        for button in ["viewer-more", "viewer-speed", "viewer-captions"] {
            rt.click(button);
            rt.frame(0.0);
            let menu = element(&rt, "viewer-player-menu");
            let m_left = menu.rect[0];
            let m_right = menu.rect[0] + menu.rect[2];
            assert!(
                menu.rect[2] >= 190.0,
                "{button} menu must be comfortably wide, got {}",
                menu.rect[2]
            );
            for el in rt.elements() {
                if el.path.starts_with(&format!("{}/", menu.path)) && el.rect[2] > 0.0 {
                    assert!(
                        el.rect[0] >= m_left - 0.5 && el.rect[0] + el.rect[2] <= m_right + 0.5,
                        "{button} child {:?} ({:?}) clipped outside menu [{m_left}..{m_right}]: {:?}",
                        el.path,
                        el.text,
                        el.rect
                    );
                }
            }
            // Close menu before opening the next one.
            rt.click(button);
            rt.frame(0.0);
        }
        player_ui::reset();
    }

    #[test]
    fn video_transport_controls_are_centered_in_the_dock() {
        player_ui::reset();
        let rt = runtime(long_clip_state(1920, 1080));
        let dock = element(&rt, "viewer-transport-capsule").rect;
        let center = element(&rt, "viewer-transport-center").rect;
        let dock_mid = dock[0] + dock[2] * 0.5;
        let center_mid = center[0] + center[2] * 0.5;
        assert!(
            (center_mid - dock_mid).abs() < 1.0,
            "transport cluster must sit dead-center in the dock: center_mid={center_mid}, dock_mid={dock_mid}"
        );
        if let Some((tc, _)) = rt.presented("viewer-timecode") {
            assert!(
                tc[0] + tc[2] <= center[0] + 0.5,
                "timecode must not overlap centered transport: tc={tc:?} center={center:?}"
            );
        }
        if let Some((right, _)) = rt.presented("viewer-transport-right") {
            assert!(
                center[0] + center[2] <= right[0] + 0.5,
                "centered transport must not overlap right options: center={center:?} right={right:?}"
            );
        }
    }

    #[test]
    fn hide_overlay_button_and_tab_hide_chrome_even_when_paused_and_windowed() {
        player_ui::reset();
        let mut rt = runtime(long_clip_state(1920, 1080));
        rt.state.viewer_clock_s = 10.0;
        rt.state.last_viewer_pointer_move_s = 10.0;
        rt.frame(0.0);
        assert!(rt.presented("viewer-transport-capsule").is_some());
        assert!(rt.presented("viewer-chrome-toggle").is_some());

        // Clicking the top-bar Hide overlay button hides both top bar and bottom video dock
        // immediately, even while paused and windowed.
        rt.click("viewer-chrome-toggle");
        rt.frame(0.0);
        assert!(rt.state.viewer_chrome_hidden);
        assert!(
            rt.presented("viewer-transport-capsule").is_none(),
            "video dock must hide immediately when Hide overlay is clicked"
        );
        assert!(
            rt.presented("viewer-top-bar").is_none(),
            "top bar must hide when Hide overlay is clicked"
        );

        // Toggle back via toggle_viewer_overlay (Tab).
        toggle_viewer_overlay(&mut rt.state);
        rt.invalidate();
        rt.frame(0.0);
        assert!(!rt.state.viewer_chrome_hidden);
        assert!(rt.presented("viewer-transport-capsule").is_some());

        // Hide via More -> Hide overlay menu item.
        rt.click("viewer-more");
        rt.frame(0.0);
        rt.click("viewer-more-overlay");
        rt.frame(0.0);
        assert!(rt.state.viewer_chrome_hidden);
        assert!(rt.presented("viewer-transport-capsule").is_none());
        player_ui::reset();
    }

    #[test]
    fn mousewheel_over_video_adjusts_playback_speed() {
        player_ui::reset();
        let mut state = long_clip_state(1920, 1080);
        state.prefs.video_rate = 1.0;
        let mut rt = runtime(state);
        let stage = element(&rt, "viewer-stage").rect;
        let (sx, sy) = (stage[0] + stage[2] * 0.5, stage[1] + stage[3] * 0.5);

        rt.wheel_event(WheelEvent::new(0.0, 120.0).at(sx, sy));
        rt.frame(0.0);
        assert!(
            rt.state.prefs.video_rate > 1.0,
            "scrolling up over video must increase playback speed, got {}",
            rt.state.prefs.video_rate
        );

        rt.wheel_event(WheelEvent::new(0.0, -120.0).at(sx, sy));
        rt.frame(0.0);
        assert!(
            (rt.state.prefs.video_rate - 1.0).abs() < 0.01,
            "scrolling down once must return to 1.0x, got {}",
            rt.state.prefs.video_rate
        );

        rt.wheel_event(WheelEvent::new(0.0, -120.0).at(sx, sy));
        rt.frame(0.0);
        assert!(
            rt.state.prefs.video_rate < 1.0,
            "scrolling down again must decrease playback speed, got {}",
            rt.state.prefs.video_rate
        );

        // Advance past the wheel gesture run, then wheel over the dock and player menu: both
        // must swallow the wheel event so it never bubbles to the video stage.
        rt.frame(1.0);
        let rate_before = rt.state.prefs.video_rate;
        let dock = element(&rt, "viewer-transport-capsule").rect;
        rt.wheel_event(WheelEvent::new(0.0, 120.0).at(dock[0] + 20.0, dock[1] + 10.0));
        rt.frame(0.0);
        assert!(
            (rt.state.prefs.video_rate - rate_before).abs() < 0.001,
            "wheel over video dock must not alter playback speed"
        );
        rt.frame(1.0);
        rt.click("viewer-more");
        rt.frame(0.0);
        let menu = element(&rt, "viewer-player-menu").rect;
        rt.wheel_event(
            WheelEvent::new(0.0, 120.0).at(menu[0] + menu[2] * 0.5, menu[1] + menu[3] * 0.5),
        );
        rt.frame(0.0);
        assert!(
            (rt.state.prefs.video_rate - rate_before).abs() < 0.001,
            "wheel over player menu must not alter playback speed"
        );
        player_ui::reset();
    }

    #[test]
    fn paused_hidden_chrome_schedules_idle_fade_wake() {
        player_ui::reset();
        let mut state = long_clip_state(1920, 1080);
        state.viewer_chrome_hidden = true;
        state.viewer_clock_s = 10.0;
        state.last_viewer_pointer_move_s = 9.0;
        assert!(
            video_wake_interval(&state).is_some(),
            "woken hidden-chrome overlay while paused must schedule fade-out wake"
        );
        state.viewer_clock_s = 13.0;
        assert!(
            video_wake_interval(&state).is_none(),
            "after idle fade completes while paused, no wake is scheduled"
        );
        player_ui::reset();
    }

    #[test]
    fn standalone_funscript_preview_renders_heatmap_and_stats() {
        fn preview_view(s: &DesktopState, _cx: &mut rune::Cx<DesktopState>) -> El {
            let theme = PhoenixTheme::studio(true);
            let path = &s.item_media_paths[&ItemId(1)].0;
            crate::funscript::ui::file_preview(s, path, &theme, (640.0, 360.0))
        }

        crate::funscript::ui::clear_standalone_preview_cache();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("demo.funscript");
        std::fs::write(
            &path,
            br#"{"version":"1.0","inverted":true,"range":90,"actions":[{"at":0,"pos":10},{"at":500,"pos":90},{"at":1000,"pos":20},{"at":2000,"pos":80}]}"#,
        )
        .expect("write funscript");

        let mut state = DesktopState::default();
        let _ = state.poll_funscript_preview_epoch();
        state.item_media_paths.insert(ItemId(1), (path.clone(), 0));
        let mut rt = Runtime::new(state, preview_view, (640.0, 360.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let mut ready = false;
        for _ in 0..200 {
            if rt.state.poll_funscript_preview_epoch() {
                rt.invalidate();
                rt.frame(0.0);
                if rt.presented("viewer-funscript-heatmap").is_some() {
                    let stats = element(&rt, "viewer-funscript-stats");
                    let txt = stats.text.as_deref().unwrap_or("");
                    assert!(txt.contains("4 actions"), "stats={txt}");
                    assert!(txt.contains("Inverted"), "stats={txt}");
                    ready = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            ready,
            "standalone funscript preview must bump poll epoch and render heatmap"
        );
        crate::funscript::ui::clear_standalone_preview_cache();
        assert!(
            rt.state.poll_funscript_preview_epoch(),
            "clearing standalone preview cache must bump poll epoch"
        );
    }
}
