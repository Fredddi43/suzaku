//! Funscript views: the heat strip on the seek bar, the live position graph, the Funscript panel
//! (script choice, sync, devices) and the settings card for the Handy keys and Intiface address.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use phoenix_core::MediaKind;
use phoenix_media::funscript::{MAX_FUNSCRIPT_BYTES, heat_color};
use phoenix_protocol::ItemSummary;
use rune::{El, Tx, WheelEvent, col, el, icon, row, text};

use super::engine::{Cmd, Link, ScriptState, Status};
use super::{Load, settings, with_session};
use crate::assets;
use crate::state::DesktopState;
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_SEMIBOLD, TYPE_META, TYPE_META_MEDIUM, TYPE_MICRO, TYPE_MICRO_TABULAR,
    TYPE_TITLE, rgba,
};

/// Text fields of the settings card; `seeded` once they hold the saved values.
#[derive(Clone)]
pub struct FunscriptUi {
    pub app_id: rune::TextEdit,
    pub key: rune::TextEdit,
    pub url: rune::TextEdit,
    pub latency: rune::TextEdit,
    seeded: bool,
    saving: bool,
    notice: Option<Result<(), String>>,
}

impl Default for FunscriptUi {
    fn default() -> Self {
        Self {
            app_id: rune::TextEdit::new(""),
            key: rune::TextEdit::new(""),
            url: rune::TextEdit::new(""),
            latency: rune::TextEdit::new(""),
            seeded: false,
            saving: false,
            notice: None,
        }
    }
}

impl FunscriptUi {
    /// Fills the fields from the saved settings once they have been read.
    pub fn seed(&mut self) {
        if self.seeded || !settings::loaded() {
            return;
        }
        self.fill(settings::get());
    }

    pub(crate) fn fill(&mut self, s: settings::Settings) {
        self.app_id.replace_text(s.handy_application_id);
        self.key.replace_text(s.handy_connection_key);
        self.url.replace_text(s.intiface_url);
        self.latency.replace_text(s.latency_ms.to_string());
        self.seeded = true;
    }

    fn validated(&self) -> Result<settings::Settings, String> {
        let latency = self
            .latency
            .text
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|n| n.unsigned_abs() <= settings::MAX_LATENCY_MS as u32)
            .ok_or("Enter a delay between −1000 and 1000 ms.")?;
        let current = settings::get();
        let next = settings::Settings {
            handy_application_id: self.app_id.text.clone(),
            handy_connection_key: self.key.text.clone(),
            intiface_url: self.url.text.clone(),
            latency_ms: latency,
            watch_folder: current.watch_folder,
            remove_source_after_import: current.remove_source_after_import,
        }
        .normalized();
        if !next.handy_connection_key.is_empty()
            && !super::handy::valid_connection_key(&next.handy_connection_key)
        {
            return Err("Use the 5–64 letters and digits shown on the Handy.".into());
        }
        super::ws::parse_url(&next.intiface_url)?;
        Ok(next)
    }

    fn save(&mut self) {
        if self.saving || !self.seeded {
            return;
        }
        match self.validated() {
            Ok(next) => {
                settings::set(next);
                self.saving = true;
                self.notice = None;
            }
            Err(error) => self.notice = Some(Err(error)),
        }
    }

    pub fn poll(&mut self, tx: &mut Tx) -> bool {
        if !self.seeded {
            self.seed();
            if self.seeded {
                return true;
            }
        }
        if self.saving
            && let Some(ok) = settings::write_result()
        {
            self.saving = false;
            self.notice = Some(if ok {
                Ok(())
            } else {
                Err("Could not save device settings to disk.".into())
            });
            return true;
        }
        if self.saving || !self.seeded {
            tx.wake_after(std::time::Duration::from_millis(80));
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Heat strip and graph
// ---------------------------------------------------------------------------

/// Height of the heat strip at the top of the seek bar's hit area.
pub const HEAT_H: f32 = 4.0;

/// Speed-coloured slices for the seek bar, `width` wide, or nothing without a script.
pub fn heat_segments(dur_ms: u64, width: f32) -> Vec<El> {
    let bins = with_session(|s| s.active.as_ref().map(|a| a.heat(dur_ms)));
    let Some(bins) = bins.filter(|b| !b.is_empty() && width > 8.0) else {
        return Vec::new();
    };
    let slices = ((width / 2.0) as usize)
        .clamp(16, 240)
        .min(bins.len().max(1));
    let seg_w = width / slices as f32;
    (0..slices)
        .map(|i| {
            let (from, to) = (
                i * bins.len() / slices,
                ((i + 1) * bins.len() / slices).max(i * bins.len() / slices + 1),
            );
            let speed = bins[from..to.min(bins.len())]
                .iter()
                .copied()
                .fold(0.0f32, f32::max);
            let (r, g, b) = heat_color(speed);
            el().key(format!("funscript-heat-{i}"))
                .pin(Some(i as f32 * seg_w), Some(1.0), None, None)
                .w(seg_w + 0.6)
                .h(HEAT_H)
                .fill(rgba(r, g, b, 1.0))
        })
        .collect()
}

const GRAPH_W: f32 = 168.0;
const GRAPH_H: f32 = 46.0;
const GRAPH_BARS: usize = 42;
/// Script time shown before and after the playhead.
const GRAPH_BEHIND_MS: i64 = 2_000;
const GRAPH_AHEAD_MS: i64 = 4_000;

/// Position of the script at video position `video_ms`, as 0–100 after offset and inversion.
fn position_now(video_ms: i64) -> Option<f32> {
    with_session(|s| {
        let a = s.active.as_ref()?;
        let p = a.script.position_at(video_ms + i64::from(a.offset_ms))?;
        Some(if a.effective_invert() { 100.0 - p } else { p })
    })
}

/// The live graph: a window of the script around the playhead as bars, with the current position
/// marked and a vertical gauge. Bars are heights of the (offset, inverted) script.
pub fn graph(video_ms: i64, theme: &PhoenixTheme) -> Option<El> {
    let current = position_now(video_ms)?;
    let step = (GRAPH_BEHIND_MS + GRAPH_AHEAD_MS) / GRAPH_BARS as i64;
    let bar_w = (GRAPH_W - 14.0) / GRAPH_BARS as f32;
    let playhead_x =
        GRAPH_BEHIND_MS as f32 / (GRAPH_BEHIND_MS + GRAPH_AHEAD_MS) as f32 * (GRAPH_W - 14.0);
    let mut bars = el()
        .key("funscript-graph-bars")
        .w(GRAPH_W - 14.0)
        .h(GRAPH_H - 12.0);
    for i in 0..GRAPH_BARS {
        let t = video_ms - GRAPH_BEHIND_MS + i as i64 * step;
        let pos = position_now(t).unwrap_or(0.0);
        let h = ((pos / 100.0) * (GRAPH_H - 14.0)).max(1.5);
        let (r, g, b) = heat_color(0.0);
        let behind = t < video_ms;
        let alpha = if behind { 0.5 } else { 0.95 };
        let color = if behind {
            rgba(
                r.saturating_add(60),
                g.saturating_add(60),
                b.saturating_add(60),
                alpha,
            )
        } else {
            theme.accent
        };
        bars = bars.child(
            el().pin(Some(i as f32 * bar_w), None, None, Some(0.0))
                .w((bar_w - 1.0).max(1.0))
                .h(h)
                .radius(1.0)
                .fill(color),
        );
    }
    bars = bars.child(
        el().pin(Some(playhead_x), Some(0.0), None, Some(0.0))
            .w(1.0)
            .fill(rgba(255, 255, 255, 0.85)),
    );
    let gauge_h = GRAPH_H - 12.0;
    let gauge = el()
        .key("funscript-gauge")
        .w(5.0)
        .h(gauge_h)
        .radius(2.5)
        .clip_rounded(2.5)
        .fill(rgba(255, 255, 255, 0.18))
        .child(
            el().pin(Some(0.0), None, None, Some(0.0))
                .w(5.0)
                .h((current / 100.0 * gauge_h).max(1.0))
                .fill(theme.accent),
        );
    Some(
        row()
            .key("funscript-graph")
            .w(GRAPH_W)
            .h(GRAPH_H)
            .px(6.0)
            .gap(4.0)
            .center_y()
            .radius(8.0)
            .continuous_corners()
            .fill(rgba(14, 15, 20, 0.78))
            .border(1.0, rgba(255, 255, 255, 0.10))
            .backdrop_blur(16.0)
            .child(bars)
            .child(gauge),
    )
}

// ---------------------------------------------------------------------------
// Panel
// ---------------------------------------------------------------------------

const PANEL_W: f32 = 300.0;

fn glass() -> El {
    col()
        .w(PANEL_W)
        .px(12.0)
        .pt(12.0)
        .pb(12.0)
        .gap(8.0)
        .fill(rgba(16, 17, 22, 0.94))
        .border_gradient(1.0, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.05))
        .backdrop_blur(24.0)
        .radius(12.0)
        .continuous_corners()
        .clip_rounded(12.0)
        .shadow(10.0, 28.0, rgba(0, 0, 0, 0.45))
        .on_press(|_s: &mut DesktopState| {})
        .on_wheel(|_s: &mut DesktopState, _ev: WheelEvent, _tx: &mut Tx| true)
}

fn small_button(key: String, label: &str, theme: &PhoenixTheme, accent: bool) -> El {
    row()
        .key(key)
        .h(26.0)
        .px(8.0)
        .center()
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .role("button")
        .label(label.to_string())
        .focusable(true)
        .press_scale(0.96)
        .fill(if accent {
            theme.accent
        } else {
            rgba(255, 255, 255, 0.10)
        })
        .hover_fill(if accent {
            theme.accent
        } else {
            rgba(255, 255, 255, 0.18)
        })
        .child(
            text(label.to_string())
                .font(TYPE_META_MEDIUM)
                .color(if accent {
                    theme.on_accent
                } else {
                    theme.glass_text_primary
                }),
        )
}

fn caption(label: &str, theme: &PhoenixTheme) -> El {
    text(label.to_string())
        .font(TYPE_MICRO)
        .color(theme.glass_text_secondary)
}

fn heading(label: &str, theme: &PhoenixTheme) -> El {
    text(label.to_string())
        .font(TYPE_META_MEDIUM)
        .color(theme.glass_text_primary)
}

fn link_text(link: &Link) -> (String, bool) {
    match link {
        Link::Off => ("Not connected".to_string(), false),
        Link::Connecting => ("Connecting…".to_string(), false),
        Link::Ready => ("Connected".to_string(), true),
        Link::Failed(why) => (why.clone(), false),
    }
}

/// The Funscript panel, anchored above the dock's right edge.
pub fn panel(
    state: &DesktopState,
    theme: &PhoenixTheme,
    item: &ItemSummary,
    stage: (f32, f32),
) -> Option<El> {
    if !with_session(|s| s.panel_open) || item.kind != MediaKind::Video {
        return None;
    }
    let status = super::engine_status();
    let playhead_ms = crate::viewer::funscript_sample(state)
        .map(|(_, pos_ms, _, _)| pos_ms)
        .unwrap_or(0);
    let (load, name, origin, source, offset, invert, axes, stitched_note, has_choice, picker) =
        with_session(|s| {
            let stitched_note = s
                .active
                .as_ref()
                .and_then(|a| a.script.metadata.suzaku.as_ref())
                .filter(|p| p.kind == "stitched" && !p.segments.is_empty())
                .map(|p| {
                    let count = p.segments.len();
                    let active_seg = p
                        .segments
                        .iter()
                        .find(|seg| playhead_ms >= seg.start_ms && playhead_ms <= seg.end_ms);
                    match active_seg {
                        Some(seg) => format!("Stitched ({count} parts) · Now: {}", seg.source_name),
                        None => format!("Stitched ({count} parts)"),
                    }
                });
            (
                s.load.clone(),
                s.active.as_ref().map(|a| a.name.clone()),
                s.active.as_ref().map(|a| a.origin.clone()),
                s.active.as_ref().map(|a| a.source),
                s.active.as_ref().map_or(0, |a| a.offset_ms),
                s.active.as_ref().is_some_and(|a| a.user_invert),
                s.active
                    .as_ref()
                    .map(|a| a.axes.clone())
                    .unwrap_or_default(),
                stitched_note,
                s.has_choice,
                s.picker.clone(),
            )
        });
    let mut body = glass().key("funscript-panel");
    body = body.child(
        row()
            .items_center()
            .gap(8.0)
            .child(icon(&assets::BOLT, 15.0).color(theme.accent))
            .child(
                text("Funscript")
                    .font(TYPE_BODY_SEMIBOLD)
                    .color(theme.glass_text_primary),
            )
            .child(el().grow(1.0))
            .child(
                small_button("funscript-setup".into(), "Device settings…", theme, false).on_press(
                    |s: &mut DesktopState, tx: &mut Tx| {
                        crate::viewer::leave_for_panel(s, tx);
                        s.open_runner_panel(super::PLUGIN_ID);
                    },
                ),
            ),
    );

    // Script and where it came from.
    let summary = match (&load, &name) {
        (Load::Error(why), _) => why.clone(),
        (Load::Resolving, _) => "Looking for a script…".to_string(),
        (_, Some(name)) => name.clone(),
        _ => "No script found for this video".to_string(),
    };
    body = body.child(heading(&summary, theme));
    if let (Some(source), Some(origin)) = (source, origin) {
        let detail = if origin.is_empty() {
            source.label().to_string()
        } else {
            format!("{} · {origin}", source.label())
        };
        body = body.child(caption(&detail, theme));
    }
    if let Some(note) = stitched_note {
        body = body.child(caption(&note, theme).key("funscript-stitched-segment"));
    }
    if axes.len() > 1 {
        let list: Vec<String> = axes.iter().map(|(a, n)| format!("{a} ({n})")).collect();
        body = body
            .child(caption(&format!("Axes: {}", list.join(", ")), theme))
            .child(caption("The main axis drives devices.", theme));
    }
    body = body.child(
        row()
            .gap(6.0)
            .child(
                small_button("funscript-load".into(), "Load funscript…", theme, false)
                    .on_press(|s: &mut DesktopState, tx: &mut Tx| super::begin_load_file(s, tx)),
            )
            .child(
                small_button("funscript-pick".into(), "From script pool", theme, false)
                    .on_press(|s: &mut DesktopState| super::toggle_picker(s)),
            )
            .child(if has_choice {
                small_button("funscript-clear".into(), "Clear", theme, false)
                    .on_press(|s: &mut DesktopState| super::clear_choice(s))
            } else {
                el()
            }),
    );
    if let Some(list) = picker {
        let mut rows = col()
            .gap(1.0)
            .max_h(150.0)
            .scroll(rune::ScrollSpec::default());
        if list.is_empty() {
            rows = rows.child(caption("No scripts in pool yet", theme));
        }
        for entry in list {
            let label = entry.label();
            let key = format!("funscript-pick-{}", entry.key_suffix());
            let picked = entry.clone();
            rows = rows.child(
                row()
                    .key(key)
                    .h(24.0)
                    .px(8.0)
                    .items_center()
                    .radius(ui::RADIUS_SMALL)
                    .role("button")
                    .label(label.clone())
                    .focusable(true)
                    .hover_fill(rgba(255, 255, 255, 0.10))
                    .child(
                        text(label)
                            .font(TYPE_META)
                            .color(theme.glass_text_primary)
                            .truncate(),
                    )
                    .on_press(move |s: &mut DesktopState| {
                        super::pick_script_entry(s, picked.clone())
                    }),
            );
        }
        body = body.child(rows);
    }

    // Sync.
    if name.is_some() {
        body = body.child(heading("Sync", theme)).child(
            row()
                .items_center()
                .gap(4.0)
                .child(
                    small_button("funscript-offset-m100".into(), "−100", theme, false).on_press(
                        |s: &mut DesktopState| super::nudge_offset(s.viewer_clock_s, Some(-100)),
                    ),
                )
                .child(
                    small_button("funscript-offset-m10".into(), "−10", theme, false).on_press(
                        |s: &mut DesktopState| super::nudge_offset(s.viewer_clock_s, Some(-10)),
                    ),
                )
                .child(
                    el().w(62.0).center().child(
                        text(format!("{offset:+} ms"))
                            .key("funscript-offset-value")
                            .font(TYPE_MICRO_TABULAR)
                            .color(theme.glass_text_primary),
                    ),
                )
                .child(
                    small_button("funscript-offset-p10".into(), "+10", theme, false).on_press(
                        |s: &mut DesktopState| super::nudge_offset(s.viewer_clock_s, Some(10)),
                    ),
                )
                .child(
                    small_button("funscript-offset-p100".into(), "+100", theme, false).on_press(
                        |s: &mut DesktopState| super::nudge_offset(s.viewer_clock_s, Some(100)),
                    ),
                )
                .child(
                    small_button("funscript-offset-reset".into(), "0", theme, false).on_press(
                        |s: &mut DesktopState| super::nudge_offset(s.viewer_clock_s, None),
                    ),
                ),
        );
        body = body
            .child(caption(
                "A positive offset makes the device act earlier.",
                theme,
            ))
            .child(
                row().gap(6.0).items_center().child(
                    small_button(
                        "funscript-invert".into(),
                        if invert {
                            "Inverted: on"
                        } else {
                            "Invert positions"
                        },
                        theme,
                        invert,
                    )
                    .on_press(|s: &mut DesktopState| super::toggle_invert(s, s.viewer_clock_s)),
                ),
            );
    }

    body = body.child(heading("Devices", theme));
    body = body.child(handy_row(state, theme, &status));
    body = body.child(intiface_rows(state, theme, &status));
    body = body.child(
        small_button(
            "funscript-stop-all".into(),
            "Stop all devices",
            theme,
            false,
        )
        .on_press(|_s: &mut DesktopState| super::stop_all_devices()),
    );
    let bottom = crate::viewer::dock_clearance(stage.1) + 4.0;
    Some(
        el().key("funscript-panel-anchor")
            .pin(
                None,
                None,
                Some(crate::viewer::DOCK_INSET_PUB + 6.0),
                Some(bottom),
            )
            .raise()
            .child(body),
    )
}

fn handy_row(state: &DesktopState, theme: &PhoenixTheme, status: &Status) -> El {
    let s = settings::get();
    let (text_, ok) = link_text(&status.handy);
    let mut lines = col().gap(3.0).child(
        row()
            .gap(8.0)
            .items_center()
            .child(heading("The Handy", theme))
            .child(el().grow(1.0))
            .child(if matches!(status.handy, Link::Ready) {
                small_button("funscript-handy-off".into(), "Disconnect", theme, false)
                    .on_press(|s: &mut DesktopState| super::disconnect_handy(s))
            } else {
                small_button("funscript-handy-on".into(), "Connect", theme, true)
                    .on_press(|s: &mut DesktopState| super::connect_handy(s))
            }),
    );
    if !s.handy_ready() {
        let missing = if settings::has_builtin_application_id() {
            "Add your Handy connection key"
        } else {
            "Add your connection key and Application ID"
        };
        lines = lines
            .child(caption(missing, theme))
            .child(caption("in Device settings first.", theme));
    }
    let mut detail = text_;
    if ok && let Some(rtd) = status.handy_rtd_ms {
        detail = format!("Connected · {rtd} ms to the Handy service");
    }
    lines = lines.child(caption(&detail, theme));
    match &status.handy_script {
        ScriptState::Sending => {
            lines = lines.child(caption("Sending the script to the Handy…", theme))
        }
        ScriptState::Ready => lines = lines.child(caption("Script ready on the Handy", theme)),
        ScriptState::Failed(why) => lines = lines.child(caption(why, theme)),
        ScriptState::None => {}
    }
    let _ = state;
    lines
}

fn intiface_rows(state: &DesktopState, theme: &PhoenixTheme, status: &Status) -> El {
    let (text_, ok) = link_text(&status.intiface);
    let mut lines = col().gap(3.0).child(
        row()
            .gap(8.0)
            .items_center()
            .child(heading("Intiface", theme))
            .child(el().grow(1.0))
            .child(if matches!(status.intiface, Link::Ready) {
                small_button("funscript-intiface-off".into(), "Disconnect", theme, false)
                    .on_press(|s: &mut DesktopState| super::disconnect_intiface(s))
            } else {
                small_button("funscript-intiface-on".into(), "Connect", theme, true)
                    .on_press(|s: &mut DesktopState| super::connect_intiface(s))
            }),
    );
    lines = lines.child(caption(&text_, theme));
    if ok {
        if status.devices.is_empty() {
            lines = lines.child(caption(
                if status.scanning {
                    "Scanning for devices…"
                } else {
                    "No devices found"
                },
                theme,
            ));
        }
        for d in &status.devices {
            let selected = status.selected == Some(d.index);
            let index = d.index;
            let kind = if d.linear {
                "linear"
            } else if d.drivable {
                "vibration"
            } else {
                "not supported"
            };
            let mut r = row()
                .key(format!("funscript-device-{index}"))
                .h(24.0)
                .px(8.0)
                .gap(6.0)
                .items_center()
                .radius(ui::RADIUS_SMALL)
                .role("button")
                .label(d.name.clone())
                .focusable(true)
                .hover_fill(rgba(255, 255, 255, 0.10))
                .child(el().w(12.0).h(12.0).center().child(if selected {
                    icon(&assets::CHECK, 12.0).color(theme.accent)
                } else {
                    el()
                }))
                .child(
                    text(d.name.clone())
                        .font(TYPE_META)
                        .color(theme.glass_text_primary)
                        .truncate(),
                )
                .child(el().grow(1.0))
                .child(caption(kind, theme));
            if d.drivable {
                r = r.on_press(move |s: &mut DesktopState| {
                    super::engine::engine(s.waker.clone()).send_intiface(Cmd::Select(Some(index)));
                });
            }
            lines = lines.child(r);
        }
        lines = lines.child(
            row()
                .gap(6.0)
                .child(
                    small_button(
                        "funscript-scan".into(),
                        if status.scanning { "Stop scan" } else { "Scan" },
                        theme,
                        false,
                    )
                    .on_press({
                        let scanning = status.scanning;
                        move |s: &mut DesktopState| {
                            super::engine::engine(s.waker.clone())
                                .send_intiface(Cmd::Scan(!scanning))
                        }
                    }),
                )
                .child(
                    small_button("funscript-test".into(), "Test stroke", theme, false).on_press(
                        |s: &mut DesktopState| {
                            super::engine::engine(s.waker.clone()).send_intiface(Cmd::TestStroke);
                        },
                    ),
                ),
        );
    }
    let _ = state;
    lines
}

/// The plugin button in the dock: lit while a script is active or its panel is open.
pub fn dock_active() -> bool {
    with_session(|s| s.active.is_some() || s.panel_open)
}

#[derive(Clone)]
struct StandalonePreview {
    path: PathBuf,
    state: StandalonePreviewState,
}

#[derive(Clone)]
enum StandalonePreviewState {
    Loading,
    Ready {
        actions: usize,
        duration_ms: u64,
        inverted: bool,
        range: u8,
        creator: Option<String>,
        heat: Arc<[f32]>,
    },
    Error(String),
}

struct StandalonePreviewCache {
    generation: u64,
    current: Option<StandalonePreview>,
}

static STANDALONE_PREVIEW_EPOCH: AtomicU64 = AtomicU64::new(0);

fn standalone_preview_slot() -> &'static Mutex<StandalonePreviewCache> {
    static SLOT: OnceLock<Mutex<StandalonePreviewCache>> = OnceLock::new();
    SLOT.get_or_init(|| {
        Mutex::new(StandalonePreviewCache {
            generation: 0,
            current: None,
        })
    })
}

/// Polls whether a background standalone `.funscript` preview parse completed since `seen`.
pub(crate) fn poll_standalone_preview_epoch(seen: &mut u64) -> bool {
    let now = STANDALONE_PREVIEW_EPOCH.load(Ordering::Acquire);
    let changed = now != *seen;
    *seen = now;
    changed
}

/// Clears any cached standalone `.funscript` preview and invalidates in-flight parses so locked
/// folder metadata can never linger across App Lock, folder re-lock, or library switches.
pub(crate) fn clear_standalone_preview_cache() {
    let mut cache = standalone_preview_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.generation = cache.generation.wrapping_add(1);
    cache.current = None;
    drop(cache);
    STANDALONE_PREVIEW_EPOCH.fetch_add(1, Ordering::AcqRel);
}

fn format_funscript_duration(ms: u64) -> String {
    let total_s = ms / 1000;
    let h = total_s / 3600;
    let m = (total_s % 3600) / 60;
    let s = total_s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Visual preview card for a standalone `.funscript` item opened in the viewer.
/// Parses the file off the UI thread once per path and wakes the UI when ready.
pub fn file_preview(
    state: &DesktopState,
    path: &std::path::Path,
    theme: &PhoenixTheme,
    stage: (f32, f32),
) -> El {
    let preview_state = {
        let mut cache = standalone_preview_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let needs_load = !cache.current.as_ref().is_some_and(|p| p.path == path);
        if needs_load {
            cache.generation = cache.generation.wrapping_add(1);
            let start_gen = cache.generation;
            cache.current = Some(StandalonePreview {
                path: path.to_path_buf(),
                state: StandalonePreviewState::Loading,
            });
            let load_path = path.to_path_buf();
            let waker = state.waker.clone();
            let spawned = std::thread::Builder::new()
                .name("suzaku-funscript-preview".into())
                .spawn(move || {
                    let result = match std::fs::metadata(&load_path) {
                        Ok(meta) if meta.len() > MAX_FUNSCRIPT_BYTES as u64 => {
                            StandalonePreviewState::Error(
                                phoenix_media::funscript::FunscriptError::TooLarge.to_string(),
                            )
                        }
                        Ok(_) => match std::fs::read(&load_path) {
                            Ok(bytes) => match phoenix_media::funscript::parse(&bytes) {
                                Ok(script) => {
                                    let duration_ms = script.duration_ms();
                                    let heat: Arc<[f32]> =
                                        script.speed_buckets(duration_ms.max(1), 160).into();
                                    StandalonePreviewState::Ready {
                                        actions: script.actions.len(),
                                        duration_ms,
                                        inverted: script.inverted,
                                        range: script.range,
                                        creator: script.metadata.creator.clone(),
                                        heat,
                                    }
                                }
                                Err(err) => StandalonePreviewState::Error(err.to_string()),
                            },
                            Err(err) => StandalonePreviewState::Error(err.to_string()),
                        },
                        Err(err) => StandalonePreviewState::Error(err.to_string()),
                    };
                    let mut cache = standalone_preview_slot()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let updated = cache.generation == start_gen
                        && cache.current.as_ref().is_some_and(|p| p.path == load_path);
                    if updated && let Some(cur) = cache.current.as_mut() {
                        cur.state = result;
                    }
                    drop(cache);
                    if updated {
                        STANDALONE_PREVIEW_EPOCH.fetch_add(1, Ordering::AcqRel);
                        if let Some(wake) = waker {
                            wake();
                        }
                    }
                });
            if spawned.is_err() {
                if let Some(cur) = cache.current.as_mut() {
                    cur.state = StandalonePreviewState::Error(
                        "Could not start background parser for this funscript.".into(),
                    );
                }
                STANDALONE_PREVIEW_EPOCH.fetch_add(1, Ordering::AcqRel);
            }
        }
        cache
            .current
            .as_ref()
            .map(|p| p.state.clone())
            .unwrap_or(StandalonePreviewState::Loading)
    };

    let card_w = (stage.0 - 24.0).clamp(220.0, 560.0);
    let inner_w = (card_w - 36.0).max(160.0);
    let mut card = col()
        .key("viewer-funscript-preview")
        .w(card_w)
        .px(18.0)
        .py(16.0)
        .gap(12.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(rgba(14, 15, 20, 0.88))
        .border(1.0, rgba(255, 255, 255, 0.14))
        .shadow(8.0, 24.0, rgba(0, 0, 0, 0.42))
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(icon(&assets::BOLT, 16.0).color(theme.accent))
                .child(
                    text("Funscript Track")
                        .font(TYPE_BODY_SEMIBOLD)
                        .color(theme.glass_text_primary),
                ),
        );

    match preview_state {
        StandalonePreviewState::Loading => {
            card = card.child(caption("Parsing funscript…", theme));
        }
        StandalonePreviewState::Error(why) => {
            card = card.child(
                text(why)
                    .font(TYPE_META)
                    .color(theme.destructive)
                    .w_full()
                    .wrap(),
            );
        }
        StandalonePreviewState::Ready {
            actions,
            duration_ms,
            inverted,
            range,
            creator,
            heat,
        } => {
            let slices = ((inner_w / 3.0) as usize)
                .clamp(24, 160)
                .min(heat.len().max(1));
            let seg_w = inner_w / slices as f32;
            let mut strip = el()
                .key("viewer-funscript-heatmap")
                .w(inner_w)
                .h(48.0)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .clip_rounded(ui::RADIUS_SMALL)
                .fill(rgba(255, 255, 255, 0.06));
            for i in 0..slices {
                let from = i * heat.len() / slices;
                let to = ((i + 1) * heat.len() / slices)
                    .max(from + 1)
                    .min(heat.len());
                let speed = heat[from..to].iter().copied().fold(0.0f32, f32::max);
                let (r, g, b) = heat_color(speed);
                let norm = (speed / phoenix_media::funscript::HEAT_FULL_SPEED).clamp(0.12, 1.0);
                let bar_h = (norm * 44.0).max(4.0);
                strip = strip.child(
                    el().key(format!("viewer-funscript-bar-{i}"))
                        .pin(Some(i as f32 * seg_w), None, None, Some(0.0))
                        .w((seg_w + 0.4).max(1.0))
                        .h(bar_h)
                        .fill(rgba(r, g, b, 0.95)),
                );
            }
            let mut stats = vec![
                format!("{actions} actions"),
                format_funscript_duration(duration_ms),
                format!("Range {range}%"),
            ];
            if inverted {
                stats.push("Inverted".to_string());
            }
            if let Some(creator) = creator {
                stats.push(creator);
            }
            card = card.child(strip).child(
                text(stats.join(" · "))
                    .key("viewer-funscript-stats")
                    .font(TYPE_MICRO_TABULAR)
                    .color(theme.glass_text_secondary)
                    .max_w(inner_w)
                    .truncate(),
            );
        }
    }

    el().key("viewer-file-preview")
        .w(stage.0)
        .h(stage.1)
        .center()
        .child(card)
}

/// The graph overlay (above the dock's left edge) for the current video.
pub fn graph_overlay(video_ms: i64, theme: &PhoenixTheme, stage: (f32, f32)) -> Option<El> {
    let g = graph(video_ms, theme)?;
    Some(
        el().key("funscript-graph-anchor")
            .pin(
                Some(crate::viewer::DOCK_INSET_PUB + 6.0),
                None,
                None,
                Some(crate::viewer::dock_clearance(stage.1) + 4.0),
            )
            .child(g),
    )
}

// ---------------------------------------------------------------------------
// Settings card
// ---------------------------------------------------------------------------

/// The "Scripts & Auto-Match" card displayed above the device settings card in the RunnerPanel.
fn scripts_and_automatch_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let hint = |t: &str| {
        text(t.to_string())
            .font(TYPE_META)
            .color(theme.text_secondary)
            .w_full()
            .wrap()
    };
    let s = settings::get();
    let snap = super::automatch::snapshot();
    let read_only = state.is_read_only();
    let metrics = format!(
        "Pool: {} scripts · Matched: {} · Stitched: {} · Review: {}",
        snap.stats.total_scripts,
        snap.stats.matched_scripts,
        snap.stats.stitched_scripts,
        snap.stats.review_count
    );

    let mut card = crate::settings::card(theme)
        .key("settings-funscript-scripts")
        .child(
            text("Scripts & Auto-Match")
                .font(TYPE_TITLE)
                .color(theme.text_primary),
        )
        .child(hint(
            "Imported .funscript files and script .zip packs stay out of your media grid and are automatically matched, stitched, or sliced as invisible sidecars next to matching videos.",
        ))
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(
                    small_button(
                        "funscript-import-files".into(),
                        "Import Scripts / ZIP…",
                        theme,
                        true,
                    )
                    .disabled(read_only)
                    .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                        super::begin_import_scripts(s, tx)
                    }),
                )
                .child(
                    small_button(
                        "funscript-import-folder".into(),
                        "Import Folder…",
                        theme,
                        false,
                    )
                    .disabled(read_only)
                    .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                        super::begin_import_script_folder(s, tx)
                    }),
                )
                .child(
                    small_button(
                        "funscript-rescan".into(),
                        if snap.running {
                            "Scanning…"
                        } else {
                            "Scan & Match"
                        },
                        theme,
                        false,
                    )
                    .disabled(read_only || snap.running)
                    .on_press(|s: &mut DesktopState| super::trigger_rescan(s)),
                ),
        )
        .child(
            text(metrics)
                .key("funscript-pool-metrics")
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary)
                .w_full()
                .wrap(),
        );

    if !snap.status_line.is_empty() {
        card = card.child(hint(&snap.status_line).key("funscript-match-status"));
    }

    // Watched Script Folder section
    let watch_label = if s.watch_folder.is_empty() {
        "None".to_string()
    } else {
        s.watch_folder.clone()
    };
    let mut watch_controls = row().w_full().items_center().gap(6.0).child(
        text(watch_label)
            .key("funscript-watch-path")
            .font(TYPE_META)
            .color(theme.text_secondary)
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
    );
    watch_controls = watch_controls.child(
        small_button(
            "funscript-watch-pick".into(),
            "Choose Folder…",
            theme,
            false,
        )
        .on_press(|s: &mut DesktopState, tx: &mut Tx| super::pick_watch_folder(s, tx)),
    );
    if !s.watch_folder.is_empty() {
        watch_controls = watch_controls.child(
            small_button("funscript-watch-clear".into(), "Clear", theme, false)
                .on_press(|s: &mut DesktopState| super::clear_watch_folder(s)),
        );
    }

    card = card
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(
            text("Watched Script Folder")
                .font(TYPE_BODY_SEMIBOLD)
                .color(theme.text_primary),
        )
        .child(watch_controls)
        .child(crate::settings::setting_row(
            "Remove imported script files from watched folder",
            "Only standalone .funscript files and pure funscript .zip packs are removed after verified import. Mixed .zip archives are never deleted.",
            crate::settings::toggle_switch(
                "set-funscript-remove-source",
                "Remove imported script files from watched folder",
                s.remove_source_after_import,
                theme,
                |s: &mut DesktopState| super::toggle_remove_source_after_import(s),
            ),
            theme,
        ));

    // Review Queue section (shown only when there are pending proposals)
    if !snap.reviews.is_empty() {
        card = card.child(el().w_full().h(1.0).fill(theme.border)).child(
            text(format!("Review Queue ({})", snap.reviews.len()))
                .font(TYPE_BODY_SEMIBOLD)
                .color(theme.text_primary),
        );
        for prop in snap.reviews.iter().take(12) {
            let pid = prop.id;
            let span = format!(
                "[{}-{}]",
                format_funscript_duration(prop.video_start_ms),
                format_funscript_duration(prop.video_end_ms)
            );
            let label = format!("{} → {} {span}", prop.pool_name, prop.video_name);
            card = card.child(
                row()
                    .key(format!("funscript-review-row-{pid}"))
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(
                        text(label)
                            .font(TYPE_META)
                            .color(theme.text_primary)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(
                        small_button(
                            format!("funscript-review-apply-{pid}"),
                            "Apply",
                            theme,
                            true,
                        )
                        .disabled(read_only)
                        .on_press(move |s: &mut DesktopState| super::apply_review(s, pid)),
                    )
                    .child(
                        small_button(
                            format!("funscript-review-dismiss-{pid}"),
                            "Dismiss",
                            theme,
                            false,
                        )
                        .disabled(read_only)
                        .on_press(move |s: &mut DesktopState| super::dismiss_review(s, pid)),
                    ),
            );
        }
    }

    card
}

/// The device form is private to the plugin panel. General preferences only
/// manage the plugin and never receive these credentials.
pub fn settings_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let form = &state.funscript_ui;
    let hint = |t: &str| {
        text(t.to_string())
            .font(TYPE_META)
            .color(theme.text_secondary)
            .w_full()
            .wrap()
    };
    let scripts_card = scripts_and_automatch_card(state, theme);
    if !form.seeded {
        return col()
            .w_full()
            .gap(12.0)
            .child(scripts_card)
            .child(hint("Loading device settings…"));
    }
    let has_builtin_app_id = settings::has_builtin_application_id();
    let app_id_label = if has_builtin_app_id {
        "Handy Application ID (optional override)"
    } else {
        "Handy Application ID"
    };
    let app_id_hint = if has_builtin_app_id {
        "Suzaku includes a built-in Handy Application ID. Leave this blank to use it, or enter your own from user.handyfeeling.com to override."
    } else {
        "Sign in at user.handyfeeling.com and create an Application ID under API tokens."
    };
    let mut card = crate::settings::card(theme)
        .key("settings-funscript")
        .child(text("The Handy").font(TYPE_TITLE).color(theme.text_primary))
        .child(hint(
            "Connecting sends the script to the Handy service. Your video stays on this computer.",
        ))
        .child(crate::settings_sections::password_field(
            "Connection key shown on the Handy",
            "set-funscript-key",
            &form.key,
            |s| {
                s.funscript_ui.notice = None;
                &mut s.funscript_ui.key
            },
            theme,
        ))
        .child(crate::settings_sections::password_field(
            app_id_label,
            "set-funscript-app-id",
            &form.app_id,
            |s| {
                s.funscript_ui.notice = None;
                &mut s.funscript_ui.app_id
            },
            theme,
        ))
        .child(hint(app_id_hint))
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(
            text("Intiface Central")
                .font(TYPE_TITLE)
                .color(theme.text_primary),
        )
        .child(crate::settings_sections::form_field(
            "Intiface address",
            "set-funscript-url",
            "ws://127.0.0.1:12345",
            &form.url,
            |s| {
                s.funscript_ui.notice = None;
                &mut s.funscript_ui.url
            },
            theme,
        ))
        .child(crate::settings_sections::form_field(
            "Device delay (ms)",
            "set-funscript-latency",
            "0",
            &form.latency,
            |s| {
                s.funscript_ui.notice = None;
                &mut s.funscript_ui.latency
            },
            theme,
        ))
        .child(hint(
            "A positive delay sends commands earlier to compensate for device response time.",
        ));
    if let Some(result) = &form.notice {
        let note = match result {
            Ok(()) => hint("Saved. Connect from the player’s Funscript menu.").color(theme.accent),
            Err(msg) => hint(msg).color(theme.destructive),
        };
        card = card.child(note.key("funscript-save-notice"));
    }
    let device_card = card.child(
        row().w_full().child(el().grow(1.0)).child(
            small_button(
                "set-funscript-save".into(),
                if form.saving {
                    "Saving…"
                } else {
                    "Save settings"
                },
                theme,
                true,
            )
            .disabled(form.saving)
            .on_press(|s: &mut DesktopState| s.funscript_ui.save()),
        ),
    );
    col()
        .w_full()
        .gap(12.0)
        .child(scripts_card)
        .child(device_card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_form_validates_before_saving_and_allows_intiface_alone() {
        let mut ui = FunscriptUi::default();
        ui.fill(settings::Settings::default());
        assert_eq!(ui.validated().unwrap(), settings::Settings::default());
        ui.latency.replace_text("12345");
        assert!(ui.validated().is_err());
        ui.latency.replace_text("-15");
        ui.key.replace_text("!");
        assert!(ui.validated().is_err());
        ui.key.replace_text("");
        ui.url.replace_text("http://typo");
        assert!(ui.validated().is_err());
        ui.url.replace_text("ws://localhost:12345");
        assert_eq!(ui.validated().unwrap().latency_ms, -15);
    }
}
