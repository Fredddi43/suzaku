//! Player extras that sit on top of the transport dock: the speed / captions / more menus, the
//! keyboard-help and playback-stats overlays, subtitle drawing, the seek bar's hover preview and
//! chapter ticks, click-vs-double-click debouncing, aspect and fill, frame screenshots and the
//! resume-position bookkeeping.
//!
//! UI state lives in a thread-local ([`Ui`]) next to the viewer's other per-clip thread-locals;
//! background work (subtitle loading, frame capture) reports through [`INBOX`] and is drained by
//! [`poll`] from the poll hook.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::media_info::{self, MediaInfo};
use super::subs::{self, SubtitleTrack};
use super::*;
use crate::theme::{TYPE_META_MEDIUM, TYPE_META_MEDIUM_TABULAR};

/// Wait before a single click toggles play/pause, so a double click (fullscreen) does not also
/// pause and resume the clip.
pub const CLICK_DELAY_S: f64 = 0.28;
/// How often the playing position is written to the resume store.
const RESUME_NOTE_EVERY_S: f64 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    Speed,
    Captions,
    More,
}

/// Picture aspect override (the clip is cropped to fill the chosen shape).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Aspect {
    #[default]
    Auto,
    Wide16x9,
    Classic4x3,
    Square,
    Ultra21x9,
    Tall9x16,
}

impl Aspect {
    pub fn ratio(self) -> Option<f32> {
        match self {
            Self::Auto => None,
            Self::Wide16x9 => Some(16.0 / 9.0),
            Self::Classic4x3 => Some(4.0 / 3.0),
            Self::Square => Some(1.0),
            Self::Ultra21x9 => Some(21.0 / 9.0),
            Self::Tall9x16 => Some(9.0 / 16.0),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Wide16x9 => "16:9",
            Self::Classic4x3 => "4:3",
            Self::Square => "1:1",
            Self::Ultra21x9 => "21:9",
            Self::Tall9x16 => "9:16",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Wide16x9,
            Self::Wide16x9 => Self::Classic4x3,
            Self::Classic4x3 => Self::Square,
            Self::Square => Self::Ultra21x9,
            Self::Ultra21x9 => Self::Tall9x16,
            Self::Tall9x16 => Self::Auto,
        }
    }
}

/// Everything a menu or key can ask the player to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Act {
    SetRate(f32),
    ToggleMenu(Menu),
    SubtitlesOff,
    SubtitleTrack(usize),
    LoadSubtitleFile,
    CycleSubtitles,
    Screenshot,
    SetPosterFrame,
    ResetPosterFrame,
    ToggleStats,
    ToggleHelp,
    ToggleFill,
    CycleAspect,
    ToggleAlwaysOnTop,
    ToggleTimeMode,
    ToggleOverlay,
    ToggleFunscript,
}

#[derive(Debug, Default)]
struct SubsSession {
    item: Option<ItemId>,
    tracks: Vec<SubtitleTrack>,
    active: Option<usize>,
    /// Sidecar files are being read.
    scanning: bool,
    /// Why the last manual load failed.
    last_error: Option<String>,
}

#[derive(Debug, Default)]
pub struct Ui {
    pub menu: Option<Menu>,
    pub help: bool,
    pub stats: bool,
    /// Show remaining time instead of the total.
    pub remaining: bool,
    pub fill: bool,
    pub aspect: Aspect,
    /// Item the fill / aspect choices belong to; another clip starts fresh.
    view_item: Option<ItemId>,
    /// `(item, fraction, x within the track, track width)` while the pointer is over the seek bar.
    pub hover: Option<(ItemId, f32, f32, f32)>,
    /// Clock stamp of an unresolved single click on the video.
    pending_click: Option<f64>,
    subs: SubsSession,
    last_resume_note_s: f64,
    resumed: Option<(ItemId, u64)>,
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui::default());
}

enum Event {
    SubtitlesScanned(ItemId, Vec<SubtitleTrack>),
    SubtitleLoaded(ItemId, Result<SubtitleTrack, String>),
    Screenshot(Result<PathBuf, String>),
}

static INBOX: Mutex<Vec<Event>> = Mutex::new(Vec::new());

fn push_event(event: Event, wake: Option<rune::Waker>) {
    INBOX.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    if let Some(wake) = wake {
        wake();
    }
}

pub fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> R {
    UI.with(|ui| f(&mut ui.borrow_mut()))
}

/// Resets menus and overlays (used by scenes and tests).
pub fn reset() {
    UI.with(|ui| *ui.borrow_mut() = Ui::default());
}

// ---------------------------------------------------------------------------
// Picture: fill and aspect
// ---------------------------------------------------------------------------

/// Size of the video box inside `max` for a clip of `native_ratio`, honouring fill and aspect.
pub fn box_size(max: (f32, f32), native_ratio: f32) -> (f32, f32) {
    let (fill, aspect) = with_ui(|u| (u.fill, u.aspect));
    if fill && aspect == Aspect::Auto {
        return max;
    }
    let ratio = aspect.ratio().unwrap_or(native_ratio);
    if max.0 / max.1 > ratio {
        (max.1 * ratio, max.1)
    } else {
        (max.0, max.0 / ratio)
    }
}

/// How the surface scales into its box: an override crops to fill, otherwise the whole picture.
pub fn surface_fit() -> SurfaceFit {
    let (fill, aspect) = with_ui(|u| (u.fill, u.aspect));
    if fill || aspect != Aspect::Auto {
        SurfaceFit::Fill
    } else {
        SurfaceFit::Fit
    }
}

fn sync_view_item(active: Option<ItemId>) {
    with_ui(|u| {
        if u.view_item != active {
            u.view_item = active;
            u.fill = false;
            u.aspect = Aspect::Auto;
            u.menu = None;
            u.hover = None;
        }
    });
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExtraKey {
    /// Alt+0–9 or plain 6–9: jump to that tenth of the clip.
    SeekTenth(u8),
    Act(Act),
}

/// Leave ratings, the app shortcut sheet, Inspector, Slideshow and Theme to the window.
pub fn extra_key(event: &rune::KeyEvent) -> Option<ExtraKey> {
    use rune::Key;
    let m = event.mods;
    if m.ctrl || m.cmd {
        return None;
    }
    let Key::Text(t) = &event.key else {
        return None;
    };
    if let [b @ b'0'..=b'9'] = t.as_bytes() {
        return (!m.shift && (m.alt || *b >= b'6')).then_some(ExtraKey::SeekTenth(b - b'0'));
    }
    if m.alt {
        return None;
    }
    if crate::shortcut_registry::is_set_poster_frame_key(event) {
        return Some(ExtraKey::Act(Act::SetPosterFrame));
    }
    Some(ExtraKey::Act(match t.to_ascii_lowercase().as_str() {
        "h" => Act::ToggleHelp,
        "i" if m.shift => Act::ToggleStats,
        "s" if m.shift => Act::Screenshot,
        "t" if m.shift => Act::ToggleTimeMode,
        "v" => Act::CycleSubtitles,
        "x" => Act::ToggleFill,
        "a" => Act::CycleAspect,
        _ => return None,
    }))
}

/// The tenth `digit` of a `dur_ms` clip, in ms (`0` is the start, `9` is 90 %).
pub fn tenth_position(digit: u8, dur_ms: u64) -> u64 {
    dur_ms / 10 * u64::from(digit.min(9))
}

/// Player-extras keys for the viewer. Returns `true` when consumed. Escape closes an open menu
/// or overlay first (so it never also closes the viewer).
pub fn handle_key(state: &mut DesktopState, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if !active_is_video(state) {
        return false;
    }
    if matches!(&event.key, rune::Key::Escape) {
        let open = with_ui(|u| u.menu.is_some() || u.help || u.stats);
        if open {
            with_ui(|u| {
                u.menu = None;
                u.help = false;
                u.stats = false;
            });
            return true;
        }
        return false;
    }
    match extra_key(event) {
        Some(ExtraKey::SeekTenth(d)) => {
            let Some(item) = active_summary(state) else {
                return false;
            };
            let (id, dur) = (item.id, transport_for(state, item).dur_ms);
            if dur == 0 {
                return false;
            }
            seek_item_to(state, id, dur, tenth_position(d, dur), true);
            true
        }
        Some(ExtraKey::Act(act)) => {
            run(state, tx, act);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

pub fn run(state: &mut DesktopState, tx: &mut Tx, act: Act) {
    match act {
        Act::SetRate(rate) => {
            set_active_video_rate(state, rate);
            with_ui(|u| u.menu = None);
        }
        Act::ToggleMenu(menu) => {
            let opened = with_ui(|u| {
                u.menu = if u.menu == Some(menu) {
                    None
                } else {
                    Some(menu)
                };
                u.menu.is_some()
            });
            if opened {
                crate::funscript::with_session(|s| s.panel_open = false);
            }
        }
        Act::SubtitlesOff => with_ui(|u| {
            u.subs.active = None;
            u.menu = None;
        }),
        Act::SubtitleTrack(i) => with_ui(|u| {
            if i < u.subs.tracks.len() {
                u.subs.active = Some(i);
            }
            u.menu = None;
        }),
        Act::CycleSubtitles => {
            let label = with_ui(|u| {
                let n = u.subs.tracks.len();
                if n == 0 {
                    return None;
                }
                u.subs.active = match u.subs.active {
                    None => Some(0),
                    Some(i) if i + 1 < n => Some(i + 1),
                    Some(_) => None,
                };
                Some(u.subs.active.map_or_else(
                    || "Subtitles off".to_string(),
                    |i| u.subs.tracks[i].name.clone(),
                ))
            });
            state.status_toast_filter = None;
            state.status_toast = Some(label.unwrap_or_else(|| {
                "No subtitle files found — use the CC menu to load one".to_string()
            }));
        }
        Act::LoadSubtitleFile => {
            with_ui(|u| u.menu = None);
            let Some(item) = active_summary(state).map(|i| i.id) else {
                return;
            };
            let options = rune::FileDialogOptions {
                title: "Load subtitles".to_string(),
                ..rune::FileDialogOptions::default()
            }
            .filter("Subtitles", &["srt", "vtt", "ass", "ssa"]);
            let wake = state.waker.clone();
            tx.open_file(
                options,
                move |s: &mut DesktopState, result, _tx| match result {
                    Ok(Some(path)) => {
                        std::thread::spawn(move || {
                            let loaded = subs::load(&path);
                            push_event(Event::SubtitleLoaded(item, loaded), wake);
                        });
                    }
                    Ok(None) => {}
                    Err(_) => {
                        s.status_toast =
                            Some("No file dialog is available on this system".to_string());
                    }
                },
            );
        }
        Act::Screenshot => {
            with_ui(|u| u.menu = None);
            begin_screenshot(state, tx);
        }
        Act::SetPosterFrame => {
            with_ui(|u| u.menu = None);
            if let Some(item) = active_summary(state) {
                let id = item.id;
                let pos_ms = transport_for(state, item).pos_ms;
                state.set_video_poster_frame(id, pos_ms);
            }
        }
        Act::ResetPosterFrame => {
            with_ui(|u| u.menu = None);
            if let Some(item) = active_summary(state) {
                state.reset_custom_thumbnail(item.id);
            }
        }
        Act::ToggleStats => with_ui(|u| {
            u.stats = !u.stats;
            u.menu = None;
        }),
        Act::ToggleHelp => with_ui(|u| {
            u.help = !u.help;
            u.menu = None;
        }),
        Act::ToggleFill => {
            let fill = with_ui(|u| {
                u.fill = !u.fill;
                u.menu = None;
                u.fill
            });
            state.status_toast = Some(
                if fill {
                    "Zoom to fill"
                } else {
                    "Fit to window"
                }
                .to_string(),
            );
        }
        Act::CycleAspect => {
            let aspect = with_ui(|u| {
                u.aspect = u.aspect.next();
                u.aspect
            });
            state.status_toast = Some(format!("Aspect ratio: {}", aspect.label()));
        }
        Act::ToggleAlwaysOnTop => {
            let next = !state.prefs.always_on_top;
            state.set_always_on_top(next);
            with_ui(|u| u.menu = None);
        }
        Act::ToggleTimeMode => with_ui(|u| u.remaining = !u.remaining),
        Act::ToggleOverlay => {
            toggle_viewer_overlay(state);
        }
        Act::ToggleFunscript => {
            with_ui(|u| u.menu = None);
            crate::funscript::with_session(|s| s.panel_open = !s.panel_open);
        }
    }
}

// ---------------------------------------------------------------------------
// Click debounce
// ---------------------------------------------------------------------------

/// A press on the picture: toggles play/pause after [`CLICK_DELAY_S`] unless a second press
/// turns it into a double click. A press while a menu is open only closes the menu.
pub fn picture_pressed(state: &mut DesktopState, tx: &mut Tx) {
    let menu_open = with_ui(|u| {
        let open = u.menu.is_some();
        u.menu = None;
        open
    });
    if menu_open {
        return;
    }
    let now = state.viewer_clock_s;
    with_ui(|u| u.pending_click = Some(now));
    tx.wake_after(std::time::Duration::from_millis(
        (CLICK_DELAY_S * 1000.0) as u64 + 20,
    ));
}

/// A double press cancels the pending single click.
pub fn picture_double_pressed() {
    with_ui(|u| u.pending_click = None);
}

// ---------------------------------------------------------------------------
// Poll hook
// ---------------------------------------------------------------------------

/// Called from the poll hooks next to the viewer clock: resolves a pending click, adopts
/// finished background work, keeps the subtitle session on the active clip and writes the resume
/// position. Returns `true` when something changed and the UI should repaint.
pub fn poll(state: &mut DesktopState, now_s: f64) -> bool {
    let mut changed = false;
    let active = if state.any_viewer_open() {
        active_summary(state)
            .filter(|it| it.kind == MediaKind::Video)
            .map(|it| it.id)
    } else {
        None
    };
    sync_view_item(active);

    let due = with_ui(|u| match u.pending_click {
        Some(t) if now_s - t >= CLICK_DELAY_S => {
            u.pending_click = None;
            true
        }
        _ => false,
    });
    if due {
        toggle_active_video_playback(state);
        changed = true;
    }

    // Background results.
    let events: Vec<Event> = std::mem::take(&mut *INBOX.lock().unwrap_or_else(|e| e.into_inner()));
    for event in events {
        changed = true;
        match event {
            Event::SubtitlesScanned(item, tracks) => with_ui(|u| {
                if u.subs.item == Some(item) {
                    u.subs.scanning = false;
                    u.subs.active = (!tracks.is_empty()).then_some(0);
                    u.subs.tracks = tracks;
                }
            }),
            Event::SubtitleLoaded(item, Ok(track)) => {
                let name = track.name.clone();
                let loaded = with_ui(|u| {
                    if u.subs.item != Some(item) {
                        return false;
                    }
                    u.subs.last_error = None;
                    u.subs.tracks.retain(|t| t.path != track.path);
                    u.subs.tracks.push(track);
                    u.subs.active = Some(u.subs.tracks.len() - 1);
                    true
                });
                if loaded {
                    state.status_toast = Some(format!("Subtitles: {name}"));
                }
            }
            Event::SubtitleLoaded(_, Err(error)) => {
                with_ui(|u| u.subs.last_error = Some(error.clone()));
                state.status_toast = Some(error);
            }
            Event::Screenshot(Ok(path)) => {
                state.status_toast = Some(format!("Saved frame to {}", path.display()));
            }
            Event::Screenshot(Err(error)) => state.status_toast = Some(error),
        }
    }

    // Subtitle session follows the active clip; sidecars load in the background.
    if let Some(id) = active {
        let start_scan = with_ui(|u| {
            if u.subs.item == Some(id) {
                return false;
            }
            u.subs = SubsSession {
                item: Some(id),
                scanning: true,
                ..SubsSession::default()
            };
            true
        });
        if start_scan && let Some(path) = state.viewer_original_path(id) {
            let wake = state.waker.clone();
            std::thread::spawn(move || {
                let tracks: Vec<SubtitleTrack> = subs::sidecars(&path)
                    .iter()
                    .filter_map(|p| subs::load(p).ok())
                    .collect();
                push_event(Event::SubtitlesScanned(id, tracks), wake);
            });
        }
    } else {
        with_ui(|u| {
            if u.subs.item.is_some() {
                u.subs = SubsSession::default();
            }
        });
    }

    if let Some((_, pos)) = with_ui(|u| u.resumed.take()) {
        state.status_toast = Some(format!("Resumed at {}", format_timecode(pos)));
        changed = true;
    }

    // Resume position.
    let due_note = with_ui(|u| {
        if now_s - u.last_resume_note_s >= RESUME_NOTE_EVERY_S {
            u.last_resume_note_s = now_s;
            true
        } else {
            false
        }
    });
    if due_note {
        note_resume_position();
    }
    changed
}

/// Writes the playing clip's position to the resume store (memory now, disk in the background).
pub fn note_resume_position() {
    NATIVE_PLAYER.with(|slot| {
        if let Some(sess) = slot.borrow().as_ref() {
            note_session(sess);
        }
    });
}

/// Records one session's position for resume.
pub(super) fn note_session(sess: &NativeVideoSession) {
    if matches!(
        sess.player.state(),
        PlayerState::Failed(_) | PlayerState::Loading
    ) {
        return;
    }
    let pos = (sess.player.time().max(0.0) * 1000.0).round() as u64;
    let dur = sess
        .player
        .duration()
        .filter(|d| d.is_finite() && *d > 0.0)
        .map_or(0, |d| (d * 1000.0).round() as u64);
    resume::note(&sess.path, pos, dur);
}

/// Remembers that a clip resumed at `pos` so the next poll can say so.
pub fn note_resumed(id: ItemId, pos: Option<u64>) {
    with_ui(|u| u.resumed = pos.map(|p| (id, p)));
}

/// Seeks a freshly created player to its saved position and returns it (for the toast).
pub fn apply_resume(player: &Player, path: &Path) -> Option<u64> {
    let pos = resume::lookup(path)?;
    player.seek(pos as f64 / 1000.0);
    Some(pos)
}

// ---------------------------------------------------------------------------
// Screenshot
// ---------------------------------------------------------------------------

/// `<video name> <timecode>.png` with characters Windows rejects replaced.
pub fn screenshot_file_name(stem: &str, pos_ms: u64) -> String {
    let safe: String = stem
        .chars()
        .map(|c| {
            if c.is_control() || "\\/:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let stamp = format_timecode(pos_ms).replace(':', "-");
    format!("{safe} {stamp}.png")
}

fn begin_screenshot(state: &mut DesktopState, tx: &mut Tx) {
    let Some(item) = active_summary(state) else {
        return;
    };
    let id = item.id;
    let pos_ms = transport_for(state, item).pos_ms;
    let Some(path) = state.viewer_original_path(id) else {
        state.status_toast = Some("No file on disk for this item".to_string());
        return;
    };
    if !phoenix_media::video::ffmpeg_available() {
        state.status_toast = Some("Saving a frame needs ffmpeg on the PATH".to_string());
        return;
    }
    let stem = path
        .file_stem()
        .map_or_else(|| "frame".to_string(), |s| s.to_string_lossy().into_owned());
    let options = rune::FileDialogOptions {
        title: "Save frame".to_string(),
        file_name: Some(screenshot_file_name(&stem, pos_ms)),
        ..rune::FileDialogOptions::default()
    }
    .filter("PNG image", &["png"]);
    let wake = state.waker.clone();
    tx.save_file(
        options,
        move |s: &mut DesktopState, result, _tx| match result {
            Ok(Some(dest)) => {
                s.status_toast = Some("Saving frame…".to_string());
                let source = path.clone();
                std::thread::spawn(move || {
                    let result = capture_frame(&source, pos_ms, &dest).map(|()| dest);
                    push_event(Event::Screenshot(result), wake);
                });
            }
            Ok(None) => {}
            Err(_) => {
                s.status_toast = Some("No file dialog is available on this system".to_string())
            }
        },
    );
}

/// Decodes the frame at `pos_ms` at full resolution and writes it as PNG to `dest`.
fn capture_frame(source: &Path, pos_ms: u64, dest: &Path) -> Result<(), String> {
    let pipeline = phoenix_media::video::FfmpegVideoPipeline::new();
    let frame = pipeline
        .extract_scrub_frame(source, pos_ms as f64 / 1000.0, 8192)
        .map_err(|e| format!("Could not capture a frame: {e}"))?;
    let image = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba)
        .ok_or_else(|| "Could not capture a frame: bad pixel data".to_string())?;
    image
        .save_with_format(dest, image::ImageFormat::Png)
        .map_err(|e| format!("Could not save the frame: {e}"))
}

// ---------------------------------------------------------------------------
// Seek-bar extras
// ---------------------------------------------------------------------------

/// Chapter starts as fractions of the clip (the start itself carries no tick).
pub fn chapter_fractions(info: &MediaInfo, dur_ms: u64) -> Vec<f32> {
    if dur_ms == 0 {
        return Vec::new();
    }
    info.chapters
        .iter()
        .filter(|c| c.start_ms > 0 && c.start_ms < dur_ms)
        .map(|c| c.start_ms as f32 / dur_ms as f32)
        .collect()
}

/// The chapter title at `ms` (the last chapter starting at or before it).
pub fn chapter_title(info: &MediaInfo, ms: u64) -> Option<&str> {
    info.chapters
        .iter()
        .rev()
        .find(|c| c.start_ms <= ms)
        .map(|c| c.title.as_str())
        .filter(|t| !t.is_empty())
}

pub fn probe_for(state: &DesktopState, id: ItemId) -> Option<Arc<MediaInfo>> {
    let path = state.viewer_original_path(id)?;
    media_info::info_for(&path, state.waker.clone())
}

/// Pointer over the seek bar: remember where, so the preview follows.
pub fn set_hover(id: ItemId, x: f32, w: f32) {
    if w.is_finite() && w > 0.0 && x.is_finite() {
        let x = x.clamp(0.0, w);
        with_ui(|u| u.hover = Some((id, x / w, x, w)));
    }
}

pub fn clear_hover() {
    with_ui(|u| u.hover = None);
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

const PANEL_FILL: Color = rgba(16, 17, 22, 0.92);

fn panel() -> El {
    col()
        .fill(PANEL_FILL)
        .border_gradient(1.0, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.05))
        .backdrop_blur(24.0)
        .radius(12.0)
        .continuous_corners()
        .clip_rounded(12.0)
        .shadow(10.0, 28.0, rgba(0, 0, 0, 0.45))
        // Presses and wheel ticks inside a panel never reach the video stage underneath.
        .on_press(|_s: &mut DesktopState| {})
        .on_wheel(|_s: &mut DesktopState, _ev: rune::WheelEvent, _tx: &mut Tx| true)
}

/// One row of a menu: label, optional right hint, a check when selected.
fn menu_row(
    key: String,
    label: String,
    hint: Option<String>,
    checked: bool,
    act: Act,
    theme: &PhoenixTheme,
) -> El {
    let mut r = row()
        .key(key)
        .w_full()
        .h(28.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .role("button")
        .label(label.clone())
        .focusable(true)
        .hover_fill(rgba(255, 255, 255, 0.10))
        .child(el().w(14.0).h(14.0).center().child(if checked {
            icon(&assets::CHECK, 13.0).color(theme.accent)
        } else {
            el()
        }))
        .child(
            text(label)
                .font(TYPE_META_MEDIUM)
                .color(theme.glass_text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if let Some(hint) = hint {
        r = r.child(
            text(hint)
                .font(TYPE_MICRO_TABULAR)
                .color(theme.glass_text_secondary),
        );
    }
    r.on_press(move |s: &mut DesktopState, tx: &mut Tx| run(s, tx, act))
}

fn menu_note(text_: String, theme: &PhoenixTheme) -> El {
    row().px(10.0).pt(6.0).pb(6.0).child(
        text(text_)
            .font(TYPE_MICRO)
            .color(theme.glass_text_secondary),
    )
}

/// Height of the transport dock above the bottom edge, for placing popups over it.
pub fn dock_clearance(stage_h: f32) -> f32 {
    let rows = if stage_h >= 300.0 { 2.0 } else { 1.0 };
    DOCK_INSET
        + 4.0
        + TIMELINE_H
        + ui::GAP_INLINE
        + rows * (DOCK_CTL_H + 2.0)
        + (rows - 1.0) * 4.0
        + 16.0
}

/// The open menu, anchored above the dock's right edge.
pub fn menu_overlay(
    state: &DesktopState,
    theme: &PhoenixTheme,
    item: &ItemSummary,
    stage: (f32, f32),
) -> Option<El> {
    let menu = with_ui(|u| u.menu)?;
    let bottom = dock_clearance(stage.1) + 4.0;
    let t = transport_for(state, item);
    let target_w: f32 = match menu {
        Menu::Speed => 196.0,
        Menu::Captions => 268.0,
        Menu::More => 296.0,
    };
    let max_w = (stage.0 - (DOCK_INSET * 2.0 + 12.0)).max(120.0);
    let menu_w = target_w.min(max_w);
    let mut body = panel()
        .key("viewer-player-menu")
        .w(menu_w)
        .px(6.0)
        .pt(6.0)
        .pb(6.0)
        .gap(1.0);
    match menu {
        Menu::Speed => {
            for rate in SPEED_LADDER {
                let on = (t.rate - rate).abs() < 0.001;
                body = body.child(menu_row(
                    format!("viewer-speed-{rate}"),
                    format_rate(rate),
                    (rate == 1.0).then(|| "normal".to_string()),
                    on,
                    Act::SetRate(rate),
                    theme,
                ));
            }
        }
        Menu::Captions => {
            let (tracks, active, scanning, error) = with_ui(|u| {
                (
                    u.subs
                        .tracks
                        .iter()
                        .map(|t| t.name.clone())
                        .collect::<Vec<_>>(),
                    u.subs.active,
                    u.subs.scanning,
                    u.subs.last_error.clone(),
                )
            });
            body = body.child(menu_row(
                "viewer-subs-off".to_string(),
                "Off".to_string(),
                Some("V".to_string()),
                active.is_none(),
                Act::SubtitlesOff,
                theme,
            ));
            for (i, name) in tracks.into_iter().enumerate() {
                body = body.child(menu_row(
                    format!("viewer-subs-track-{i}"),
                    name,
                    None,
                    active == Some(i),
                    Act::SubtitleTrack(i),
                    theme,
                ));
            }
            if scanning {
                body = body.child(menu_note("Looking for subtitle files…".to_string(), theme));
            }
            body = body.child(menu_row(
                "viewer-subs-load".to_string(),
                "Load file…".to_string(),
                Some(".srt .vtt .ass".to_string()),
                false,
                Act::LoadSubtitleFile,
                theme,
            ));
            if let Some(error) = error {
                body = body.child(menu_note(error, theme));
            }
            if let Some(info) = probe_for(state, item.id)
                && !info.embedded_subtitles.is_empty()
            {
                body = body.child(menu_note(
                    format!(
                        "{} embedded track(s) can't be shown by this player. Extract them to a .srt next to the video.",
                        info.embedded_subtitles.len()
                    ),
                    theme,
                ));
            }
        }
        Menu::More => {
            let (fill, aspect, stats, remaining) =
                with_ui(|u| (u.fill, u.aspect, u.stats, u.remaining));
            let rows = [
                (
                    "viewer-more-shot",
                    "Save frame…",
                    Some("Shift+S"),
                    false,
                    Act::Screenshot,
                ),
                (
                    "viewer-more-poster",
                    "Set current frame as cover",
                    Some("Shift+C"),
                    false,
                    Act::SetPosterFrame,
                ),
                (
                    "viewer-more-reset-poster",
                    "Restore original cover",
                    None,
                    false,
                    Act::ResetPosterFrame,
                ),
                (
                    "viewer-more-stats",
                    "Playback stats",
                    Some("Shift+I"),
                    stats,
                    Act::ToggleStats,
                ),
                (
                    "viewer-more-help",
                    "Keyboard shortcuts",
                    Some("H"),
                    false,
                    Act::ToggleHelp,
                ),
                (
                    "viewer-more-fill",
                    "Zoom to fill",
                    Some("X"),
                    fill,
                    Act::ToggleFill,
                ),
                (
                    "viewer-more-time",
                    "Show time remaining",
                    Some("Shift+T"),
                    remaining,
                    Act::ToggleTimeMode,
                ),
                (
                    "viewer-more-top",
                    "Window on top",
                    None,
                    state.prefs.always_on_top,
                    Act::ToggleAlwaysOnTop,
                ),
                (
                    "viewer-more-overlay",
                    if state.viewer_chrome_hidden {
                        "Show overlay"
                    } else {
                        "Hide overlay"
                    },
                    Some("Tab"),
                    state.viewer_chrome_hidden,
                    Act::ToggleOverlay,
                ),
            ];
            for (key, label, hint, on, act) in rows {
                body = body.child(menu_row(
                    key.to_string(),
                    label.to_string(),
                    hint.map(str::to_string),
                    on,
                    act,
                    theme,
                ));
            }
            if crate::funscript::enabled(state) {
                let panel_open = crate::funscript::with_session(|s| s.panel_open);
                body = body.child(menu_row(
                    "viewer-more-funscript".to_string(),
                    "Funscript…".to_string(),
                    None,
                    panel_open,
                    Act::ToggleFunscript,
                    theme,
                ));
            }
            body = body.child(menu_row(
                "viewer-more-aspect".to_string(),
                format!("Aspect ratio: {}", aspect.label()),
                Some("A".to_string()),
                aspect != Aspect::Auto,
                Act::CycleAspect,
                theme,
            ));
        }
    }
    Some(
        el().key("viewer-player-menu-anchor")
            .pin(None, None, Some(DOCK_INSET + 6.0), Some(bottom))
            .raise()
            .child(body),
    )
}

/// The subtitle line for the current position, drawn above the dock.
pub fn subtitle_overlay(
    state: &DesktopState,
    item: &ItemSummary,
    stage: (f32, f32),
    dock_visible: bool,
) -> Option<El> {
    let (item_ok, line) = with_ui(|u| {
        let ok = u.subs.item == Some(item.id);
        let line = u
            .subs
            .active
            .and_then(|i| u.subs.tracks.get(i))
            .and_then(|t| {
                let pos = transport_for(state, item).pos_ms;
                subs::active(&t.cues, pos).map(|c| c.text.clone())
            });
        (ok, line)
    });
    if !item_ok {
        return None;
    }
    let line = line?;
    let size = (stage.1 * 0.034).clamp(14.0, 26.0);
    let bottom = if dock_visible {
        dock_clearance(stage.1) + 8.0
    } else {
        28.0
    };
    Some(
        el().key("viewer-subtitle")
            .pin(Some(24.0), None, Some(24.0), Some(bottom))
            .center()
            .child(
                el().px(12.0)
                    .pt(5.0)
                    .pb(5.0)
                    .radius(6.0)
                    .fill(rgba(0, 0, 0, 0.62))
                    .center()
                    .child(
                        text(line)
                            .font(rune::TextStyle::new(size, 600.0))
                            .color(rgba(255, 255, 255, 1.0)),
                    ),
            ),
    )
}

/// Time (and chapter, and frame preview) bubble over the seek bar while the pointer is on it.
pub fn hover_preview(
    state: &DesktopState,
    theme: &PhoenixTheme,
    item: &ItemSummary,
    stage: (f32, f32),
) -> Option<El> {
    let (id, frac, x, _w) = with_ui(|u| u.hover)?;
    if id != item.id {
        return None;
    }
    let t = transport_for(state, item);
    if t.dur_ms == 0 {
        return None;
    }
    let ms = (f64::from(frac) * t.dur_ms as f64).round() as u64;
    let has_frame = state.scrub.hover_frame(id, frac);
    let chapter = probe_for(state, id).and_then(|i| chapter_title(&i, ms).map(str::to_string));
    let thumb_w = 168.0;
    let thumb_h = 94.0;
    let width = thumb_w + 8.0;
    let center = DOCK_INSET + DOCK_PAD_X + x;
    let left = (center - width / 2.0).clamp(6.0, (stage.0 - width - 6.0).max(6.0));
    let mut bubble = panel()
        .key("viewer-seek-preview")
        .w(width)
        .px(4.0)
        .pt(4.0)
        .pb(4.0)
        .gap(4.0)
        .items_center();
    if has_frame {
        bubble = bubble.child(
            el().key("viewer-seek-preview-frame")
                .size(thumb_w, thumb_h)
                .radius(6.0)
                .clip_rounded(6.0)
                .fill(rgba(0, 0, 0, 1.0))
                .pixels_fit(&state.scrub.hover_display, SurfaceFit::Fit),
        );
    } else if state.scrub.is_unavailable() {
        bubble = bubble.child(
            text("Needs ffmpeg for previews")
                .key("viewer-seek-preview-hint")
                .font(TYPE_MICRO)
                .color(theme.glass_text_secondary),
        );
    }
    if let Some(chapter) = chapter {
        bubble = bubble.child(
            text(chapter)
                .font(TYPE_MICRO)
                .color(theme.glass_text_secondary),
        );
    }
    bubble = bubble.child(
        text(format_timecode(ms))
            .key("viewer-seek-preview-time")
            .font(TYPE_META_MEDIUM)
            .color(theme.glass_text_primary),
    );
    Some(
        el().key("viewer-seek-preview-anchor")
            .pin(Some(left), None, None, Some(dock_clearance(stage.1) + 2.0))
            .raise()
            .child(bubble),
    )
}

const SHORTCUTS: &[(&str, &str)] = &[
    ("Space / K", "Play / pause"),
    ("← / →", "Back / forward 5 s"),
    ("Alt + ← / →", "Back / forward 10 s"),
    ("Shift / Ctrl + ← →", "3 s / 30 s"),
    (", / .", "Previous / next frame"),
    ("[ / ]", "Slower / faster"),
    ("Scroll wheel", "Playback speed"),
    ("Backspace", "Normal speed"),
    ("Alt + 0 – 9", "Jump to 0 – 90 %"),
    ("↑ / ↓", "Volume"),
    ("M", "Mute"),
    ("Tab", "Hide / show overlay"),
    ("F", "Fullscreen"),
    ("Double-click", "Fullscreen"),
    ("B", "A–B repeat"),
    ("V", "Subtitles on / next / off"),
    ("Shift+T", "Elapsed / remaining time"),
    ("X / A", "Zoom to fill / aspect"),
    ("Shift+S", "Save frame"),
    ("Shift+C", "Set frame as cover"),
    ("Shift+I", "Playback stats"),
    ("N / P", "Next / previous video"),
    ("H", "This list"),
];

pub fn help_overlay(theme: &PhoenixTheme) -> Option<El> {
    if !with_ui(|u| u.help) {
        return None;
    }
    let half = SHORTCUTS.len().div_ceil(2);
    let column = |rows: &[(&str, &str)]| -> El {
        let mut c = col().gap(2.0).w(250.0);
        for (keys, what) in rows {
            c = c.child(
                row()
                    .h(24.0)
                    .gap(10.0)
                    .items_center()
                    .child(
                        el().w(112.0).child(
                            text(*keys)
                                .font(TYPE_META_MEDIUM)
                                .color(theme.glass_text_primary),
                        ),
                    )
                    .child(
                        text(*what)
                            .font(TYPE_META)
                            .color(theme.glass_text_secondary),
                    ),
            );
        }
        c
    };
    Some(
        el().key("viewer-help-anchor")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .center()
            .raise()
            .child(
                panel()
                    .key("viewer-help")
                    .px(18.0)
                    .pt(18.0)
                    .pb(18.0)
                    .gap(12.0)
                    .child(
                        text("Keyboard shortcuts")
                            .font(TYPE_TITLE)
                            .color(theme.glass_text_primary),
                    )
                    .child(
                        row()
                            .gap(28.0)
                            .child(column(&SHORTCUTS[..half]))
                            .child(column(&SHORTCUTS[half..])),
                    )
                    .child(
                        text("Esc or H closes this list")
                            .font(TYPE_MICRO)
                            .color(theme.glass_text_secondary),
                    ),
            ),
    )
}

/// Lines of the stats overlay, `(label, value)`.
pub fn stats_lines(state: &DesktopState, item: &ItemSummary) -> Vec<(&'static str, String)> {
    let t = transport_for(state, item);
    let (native_size, frame_s, failed) = NATIVE_PLAYER.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|s| s.item_id == item.id)
            .map_or((None, None, false), |s| {
                (
                    s.player.natural_size(),
                    s.player.frame_duration(),
                    matches!(s.player.state(), PlayerState::Failed(_)),
                )
            })
    });
    let info = probe_for(state, item.id);
    let mut lines = Vec::new();
    let (w, h) = native_size
        .or_else(|| info.as_ref().map(|i| (i.width, i.height)))
        .unwrap_or((item.width, item.height));
    if w > 0 && h > 0 {
        lines.push(("Resolution", format!("{w} × {h}")));
    }
    if let Some(info) = info.as_ref() {
        if !info.video_codec.is_empty() {
            lines.push(("Video", info.video_codec.to_uppercase()));
        }
        let fps = if info.fps > 0.0 {
            Some(info.fps)
        } else {
            frame_s.filter(|f| *f > 0.0).map(|f| (1.0 / f) as f32)
        };
        if let Some(fps) = fps {
            lines.push(("Frame rate", format!("{fps:.2} fps")));
        }
        if info.bitrate > 0 {
            lines.push(("Bitrate", media_info::format_bitrate(info.bitrate)));
        }
        if !info.container.is_empty() {
            lines.push(("Container", info.container.clone()));
        }
        for (i, a) in info.audio.iter().enumerate() {
            let lang = a
                .language
                .as_deref()
                .map_or(String::new(), |l| format!(" · {l}"));
            lines.push((
                if i == 0 { "Audio" } else { "" },
                format!("{} {}ch{lang}", a.codec.to_uppercase(), a.channels),
            ));
        }
        if !info.chapters.is_empty() {
            lines.push(("Chapters", info.chapters.len().to_string()));
        }
    } else if let Some(fps) = frame_s.filter(|f| *f > 0.0) {
        lines.push(("Frame rate", format!("{:.2} fps", 1.0 / fps)));
    }
    lines.push((
        "Position",
        format!(
            "{} / {}",
            format_timecode(t.pos_ms),
            format_timecode(t.dur_ms)
        ),
    ));
    lines.push(("Speed", format_rate(t.rate)));
    lines.push((
        "Decoder",
        if failed {
            "can't play here".to_string()
        } else if t.native {
            "hardware player".to_string()
        } else {
            "preview only".to_string()
        },
    ));
    lines.push(("Dropped frames", "not reported by the player".to_string()));
    lines
}

pub fn stats_overlay(state: &DesktopState, theme: &PhoenixTheme, item: &ItemSummary) -> Option<El> {
    if !with_ui(|u| u.stats) {
        return None;
    }
    let mut body = panel()
        .key("viewer-stats")
        .px(12.0)
        .pt(12.0)
        .pb(12.0)
        .gap(3.0)
        .min_w(230.0);
    body = body.child(
        row().gap(8.0).items_center().child(
            text("Playback stats")
                .font(TYPE_BODY_SEMIBOLD)
                .color(theme.glass_text_primary),
        ),
    );
    for (label, value) in stats_lines(state, item) {
        body = body.child(
            row()
                .gap(14.0)
                .child(
                    el().w(96.0).child(
                        text(label)
                            .font(TYPE_META)
                            .color(theme.glass_text_secondary),
                    ),
                )
                .child(
                    text(value)
                        .font(TYPE_META_MEDIUM_TABULAR)
                        .color(theme.glass_text_primary),
                ),
        );
    }
    Some(
        el().key("viewer-stats-anchor")
            .pin(Some(12.0), Some(12.0), None, None)
            .raise()
            .child(body),
    )
}

/// The dock's time label: `elapsed / total`, or `elapsed / −remaining`.
pub fn time_label(pos_ms: u64, dur_ms: u64) -> String {
    if with_ui(|u| u.remaining) {
        format!(
            "{} / −{}",
            format_timecode(pos_ms),
            format_timecode(dur_ms.saturating_sub(pos_ms))
        )
    } else {
        format!("{} / {}", format_timecode(pos_ms), format_timecode(dur_ms))
    }
}

/// Puts the player extras into a named state for `--snap` scenes and tests: `help`, `stats`,
/// `speed`, `more`, `captions` (menu open) and `subtitles` (a subtitle line, a seek-bar hover bubble
/// and remaining time).
pub fn scene(state: &DesktopState, which: &str) {
    reset();
    let id = state.selected_item;
    with_ui(|u| u.view_item = id);
    with_ui(|u| match which {
        "help" => u.help = true,
        "stats" => u.stats = true,
        "speed" => u.menu = Some(Menu::Speed),
        "more" => u.menu = Some(Menu::More),
        "captions" => {
            u.menu = Some(Menu::Captions);
            u.subs = SubsSession {
                item: id,
                tracks: vec![demo_track("movie.en.srt"), demo_track("movie.ja.srt")],
                active: Some(0),
                ..SubsSession::default()
            };
        }
        "subtitles" => {
            u.remaining = true;
            u.subs = SubsSession {
                item: id,
                tracks: vec![demo_track("movie.en.srt")],
                active: Some(0),
                ..SubsSession::default()
            };
            if let Some(id) = id {
                u.hover = Some((id, 0.4, 400.0, 1000.0));
            }
        }
        _ => {}
    });
}

fn demo_track(name: &str) -> SubtitleTrack {
    SubtitleTrack {
        name: name.to_string(),
        path: PathBuf::from(name),
        cues: vec![subs::Cue {
            start_ms: 0,
            end_ms: 3_600_000,
            text: "Keep your eyes on the lanterns.\nThey light the way back.".to_string(),
        }],
    }
}

/// Whether subtitles are on (lights the CC button).
pub fn subtitles_active() -> bool {
    with_ui(|u| u.subs.active.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> rune::KeyEvent {
        rune::KeyEvent {
            key: rune::Key::Text(s.to_string()),
            mods: rune::Mods::default(),
        }
    }

    #[test]
    fn digits_seek_tenths_and_letters_map_to_acts() {
        for app_key in ["0", "1", "2", "3", "4", "5", "?", "I", "L", "S", "T"] {
            assert_eq!(extra_key(&key(app_key)), None, "{app_key}");
        }
        let mut alt = key("5");
        alt.mods.alt = true;
        assert_eq!(extra_key(&alt), Some(ExtraKey::SeekTenth(5)));
        assert_eq!(extra_key(&key("6")), Some(ExtraKey::SeekTenth(6)));
        assert_eq!(extra_key(&key("h")), Some(ExtraKey::Act(Act::ToggleHelp)));
        let mut stats = key("I");
        stats.mods.shift = true;
        assert_eq!(extra_key(&stats), Some(ExtraKey::Act(Act::ToggleStats)));
        assert_eq!(
            extra_key(&key("v")),
            Some(ExtraKey::Act(Act::CycleSubtitles))
        );
        assert_eq!(extra_key(&key("q")), None);
        assert_eq!(tenth_position(0, 100_000), 0);
        assert_eq!(tenth_position(9, 100_000), 90_000);
    }

    #[test]
    fn aspect_cycles_through_every_shape_and_back() {
        let mut a = Aspect::Auto;
        for _ in 0..6 {
            a = a.next();
        }
        assert_eq!(a, Aspect::Auto);
        assert_eq!(Aspect::Square.ratio(), Some(1.0));
    }

    #[test]
    fn fill_takes_the_whole_stage_and_aspect_reshapes_the_box() {
        reset();
        assert_eq!(box_size((800.0, 400.0), 2.0), (800.0, 400.0));
        assert_eq!(box_size((800.0, 600.0), 2.0), (800.0, 400.0));
        with_ui(|u| u.fill = true);
        assert_eq!(box_size((800.0, 600.0), 2.0), (800.0, 600.0));
        assert_eq!(surface_fit(), SurfaceFit::Fill);
        with_ui(|u| u.aspect = Aspect::Square);
        assert_eq!(box_size((800.0, 600.0), 2.0), (600.0, 600.0));
        reset();
        assert_eq!(surface_fit(), SurfaceFit::Fit);
    }

    #[test]
    fn screenshot_names_are_filesystem_safe() {
        assert_eq!(screenshot_file_name("a:b/c", 83_000), "a_b_c 1-23.png");
    }

    #[test]
    fn chapter_ticks_skip_the_start_and_titles_follow_position() {
        let info = MediaInfo {
            chapters: vec![
                media_info::Chapter {
                    start_ms: 0,
                    title: "Intro".into(),
                },
                media_info::Chapter {
                    start_ms: 30_000,
                    title: "Main".into(),
                },
            ],
            ..MediaInfo::default()
        };
        assert_eq!(chapter_fractions(&info, 60_000), vec![0.5]);
        assert_eq!(chapter_title(&info, 10_000), Some("Intro"));
        assert_eq!(chapter_title(&info, 40_000), Some("Main"));
    }

    #[test]
    fn time_label_toggles_between_total_and_remaining() {
        reset();
        assert_eq!(time_label(10_000, 70_000), "0:10 / 1:10");
        with_ui(|u| u.remaining = true);
        assert_eq!(time_label(10_000, 70_000), "0:10 / −1:00");
        reset();
    }

    #[test]
    fn shift_c_maps_to_set_poster_frame_action() {
        let shift = rune::Mods {
            shift: true,
            ..rune::Mods::default()
        };
        assert_eq!(
            extra_key(&rune::KeyEvent {
                key: rune::Key::Text("C".into()),
                mods: shift,
            }),
            Some(ExtraKey::Act(Act::SetPosterFrame))
        );
    }
}
