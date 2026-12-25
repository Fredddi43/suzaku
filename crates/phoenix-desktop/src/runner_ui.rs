//! The Plugins button: a popover listing the plugins that have a panel, the generic runner panel for plugin commands, and the
//! Autotagger panel (run, tune, models).
//!
//! Everything slow lives elsewhere: jobs run in `plugin_jobs`, files and python are read by workers in `autotagger`, downloads run in
//! `model_download`. The views here only read snapshots those hand out (a short lock), so opening the popover or the panel never
//! waits on a disk, a process or the network.

use std::time::{SystemTime, UNIX_EPOCH};

use rune::{Align, Color, Cx, El, ScrollSpec, TextEdit, Tx, col, el, icon, row, text, text_input};

use crate::assets;
use crate::autotagger::{
    self, Install, InstallStatus, LabelFilter, ModelStatus, PassKind, PassState, Probe,
    RollbackStep, Run, Scope, ScopeKind, Source, Tab,
};
use crate::command_palette::{
    modal_header, modal_panel, modal_scrim, section_label, shadow_color, with_alpha,
};
use crate::model_download::{self, Phase};
use crate::plugin_jobs::{self, JobSnapshot, JobSpec, JobState};
use crate::plugins::{self, PluginManifest};
use crate::settings::{card, segmented_control, setting_row, small_button, toggle_switch};
use crate::state::{DesktopState, SettingsTab};
use crate::tagger_config::{self, Policy};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_CONTROL_MEDIUM, TYPE_META, TYPE_META_MEDIUM,
    TYPE_META_TABULAR, TYPE_MICRO, TYPE_MICRO_SEMIBOLD, TYPE_SUBHEAD, rgba,
};
use rune::Side;

const PANEL_WIDTH: f32 = 800.0;
const WINDOW_MARGIN: f32 = 24.0;
/// Rows of the long lists (labels, folder rules) shown at once.
const PAGE_ROWS: usize = 12;
const LOG_LINES: usize = 12;

// Status text must stay legible on the matching translucent chip as well as the card.
fn success(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(74, 222, 128, 1.0)
    } else {
        rgba(15, 94, 59, 1.0)
    }
}

fn warning(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(250, 204, 21, 1.0)
    } else {
        rgba(119, 68, 8, 1.0)
    }
}

fn failure(theme: &PhoenixTheme) -> Color {
    if theme.dark {
        rgba(255, 132, 132, 1.0)
    } else {
        rgba(153, 35, 44, 1.0)
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── State ────────────────────────────────────────────────────────────────────────────────────

impl DesktopState {
    pub fn tagger_install(&self) -> Install {
        Install::from_prefs(&self.prefs.tagger)
    }

    pub fn toggle_runner_popover(&mut self) {
        let open = !self.runner_popover_open;
        self.runner_popover_open = open;
        if open {
            self.open_overlay_exclusive(crate::overlays::Overlay::RunnerPopover);
        }
    }

    fn open_overlay_exclusive(&mut self, overlay: crate::overlays::Overlay) {
        for other in self.open_overlays() {
            if other != overlay {
                self.close_overlay(other);
            }
        }
    }

    /// Opens a plugin's runner panel (the Autotagger, or a plugin with command actions).
    pub fn open_runner_panel(&mut self, id: &str) {
        if id == crate::prompt_tags::PLUGIN_ID {
            self.runner_popover_open = false;
            if let Err(msg) =
                self.start_tag_review(&self.selection_ids(), crate::tag_review::Source::Prompt)
            {
                self.quick_toast(msg);
            }
            return;
        }
        if id == crate::funscript::PLUGIN_ID {
            if !crate::funscript::enabled(self) {
                return;
            }
            self.funscript_ui = Default::default();
            self.funscript_ui.seed();
        }
        if id == autotagger::PLUGIN_ID && !plugins::is_plugin_enabled(self, autotagger::PLUGIN_ID) {
            return;
        }
        self.open_overlay_exclusive(crate::overlays::Overlay::RunnerPanel);
        self.runner_popover_open = false;
        self.runner_panel = Some(id.to_string());
        self.runner_log_open = false;
        if id == autotagger::PLUGIN_ID {
            let install = self.tagger_install();
            let panel = &mut self.tagger_panel;
            panel.open = true;
            panel.install_edit = TextEdit::new(install.root.to_string_lossy().as_ref());
            panel.notice = None;
            let wake = self.waker.clone();
            self.tagger_panel.begin_probe(install.clone(), wake.clone());
            self.tagger_panel.begin_load(install, wake);
        }
    }

    pub fn close_runner_panel(&mut self) {
        if self.runner_panel.as_deref() == Some(crate::funscript::PLUGIN_ID) {
            self.funscript_ui = Default::default();
        }
        self.runner_panel = None;
        self.tagger_panel.open = false;
    }

    fn start_tagger(&mut self, install: Install, run: Run) {
        if self.tagger_panel.starting() {
            return;
        }
        if install != self.tagger_install()
            || !plugins::is_plugin_enabled(self, autotagger::PLUGIN_ID)
        {
            self.tagger_panel.notice = Some((
                false,
                "Check the active tagger and installation folder before starting.".into(),
            ));
            return;
        }
        let writes = matches!(
            run,
            Run::Pass { .. } | Run::Malform { write: true, .. } | Run::Rollback { dry: false, .. }
        );
        if writes && self.reject_if_item_edit_blocked("run the autotagger") {
            return;
        }
        let root = self
            .live_library
            .as_ref()
            .and_then(|lib| lib.library_root.clone());
        if root.is_none() && !matches!(run, Run::Setup) {
            self.tagger_panel.notice = Some((
                false,
                "Open a library before running the autotagger.".into(),
            ));
            return;
        }
        self.tagger_panel
            .begin_run(install, run, root, self.waker.clone());
    }

    /// Read the controls again on press. The view only needs an O(1) count.
    fn start_pass(&mut self, install: Install, kind: PassKind) {
        if self.tagger_panel.starting() || self.reject_if_item_edit_blocked("run the autotagger") {
            return;
        }
        let panel = &self.tagger_panel;
        let Some(limit) = item_limit(&panel.limit_edit.text) else {
            self.tagger_panel.notice = Some((
                false,
                "Enter a positive item limit or leave it blank.".into(),
            ));
            return;
        };
        let scope = match panel.scope {
            ScopeKind::New => Scope::New,
            ScopeKind::Folder => Scope::Folder(panel.scope_edit.text.clone()),
            ScopeKind::Search => Scope::Search(panel.scope_edit.text.clone()),
            ScopeKind::Selection => {
                let Some(lib) = self
                    .live_library
                    .as_ref()
                    .filter(|_| self.selection_count() > 0)
                else {
                    self.tagger_panel.notice =
                        Some((false, "Select files in the library before starting.".into()));
                    return;
                };
                Scope::Selection {
                    database: lib.db_path.clone(),
                    ids: self.unordered_selection(),
                }
            }
        };
        self.start_tagger(
            install,
            Run::Pass {
                kind,
                new: true,
                scope,
                limit,
            },
        );
    }

    /// `(runnable plugins, running jobs)` for the Plugins button's badge.
    pub fn runner_badge(&self) -> (usize, usize) {
        (
            plugins::runnable_plugins(self).len(),
            plugin_jobs::global().active_count(),
        )
    }
}

/// Applies finished workers, notices a job ending, starts the nightly pass. `true` when the window should repaint.
pub fn drain(state: &mut DesktopState, tx: &mut Tx) -> bool {
    let install = state.tagger_install();
    let allowed =
        !state.prefs.read_only_mode && plugins::is_plugin_enabled(state, autotagger::PLUGIN_ID);
    let library = state
        .live_library
        .as_ref()
        .and_then(|l| l.library_root.as_deref());
    state.tagger_panel.check_pending(
        &install,
        library,
        allowed && !state.actions.worker_in_flight,
    );
    let mut changed = state.tagger_panel.drain(&install, state.waker.clone());
    if state.runner_panel.as_deref() == Some(crate::funscript::PLUGIN_ID) {
        changed |= state.funscript_ui.poll(tx);
    }
    let mgr = plugin_jobs::global();
    let (status, same_library, event) = mgr
        .inspect(autotagger::PLUGIN_ID, |r| {
            let same = autotagger::same_context(&r.spec, &install, library);
            let stopping = (!allowed || !same) && r.state == JobState::Running;
            let ended = state.tagger_panel.was_active && !r.state.is_active();
            (Some(r.state), same, (stopping || ended).then(|| r.clone()))
        })
        .unwrap_or_default();
    let active = status.is_some_and(JobState::is_active);
    if let Some(r) = event.as_ref().filter(|r| r.state == JobState::Running) {
        if r.spec.resume_args.is_some() {
            let _ = mgr.pause(autotagger::PLUGIN_ID);
        } else if r.spec.kind == "rollback" {
            let _ = mgr.cancel(autotagger::PLUGIN_ID);
        }
    }
    if state.tagger_panel.was_active && !active {
        if let Some(r) = &event {
            state.status_toast = Some(match r.state {
                JobState::Succeeded => format!("{} finished", r.spec.label),
                JobState::Failed => format!(
                    "{} failed: {}",
                    r.spec.label,
                    r.error.clone().unwrap_or_default()
                ),
                JobState::Paused => format!("{} paused", r.spec.label),
                JobState::Cancelled => format!("{} cancelled", r.spec.label),
                _ => format!("{} stopped", r.spec.label),
            });
            // The scheduled image pass hands over to the video pass.
            if state.tagger_panel.chain_videos {
                state.tagger_panel.chain_videos = false;
                if allowed
                    && same_library
                    && r.state == JobState::Succeeded
                    && r.spec.kind == "image"
                {
                    let run = Run::Pass {
                        kind: PassKind::Video,
                        new: true,
                        scope: Scope::New,
                        limit: 0,
                    };
                    state.start_tagger(install.clone(), run);
                }
            }
        }
        changed = true;
    }
    state.tagger_panel.was_active = active;
    // A wake polls the app. Without a changed value Rune keeps the old frame.
    // Only tick when this job's clock is visible, even while its log is quiet.
    let clock = state
        .runner_panel
        .as_deref()
        .filter(|id| *id != autotagger::PLUGIN_ID || state.tagger_panel.tab == Tab::Run)
        .and_then(|id| {
            mgr.inspect(id, |r| r.state.is_active().then_some(r.started_ms))
                .flatten()
        });
    if let Some(start) = clock {
        let (seconds, wait) = clock_tick(start, now_ms());
        changed |= state.runner_elapsed.replace(seconds) != Some(seconds);
        tx.wake_after(wait);
    } else {
        state.runner_elapsed = None;
    }
    if state
        .tagger_panel
        .downloads
        .iter()
        .any(|(_, d)| d.progress().active())
    {
        tx.wake_after(std::time::Duration::from_millis(500));
    }
    // Nightly pass: opt-in, only while Suzaku is open.
    if allowed
        && state.prefs.tagger.schedule_enabled
        && state
            .live_library
            .as_ref()
            .is_some_and(|l| l.library_root.is_some())
    {
        let now = autotagger::local_now();
        tx.wake_after(autotagger::schedule_wait(&state.prefs.tagger, now));
        let pending = matches!(
            status,
            Some(JobState::Paused | JobState::Interrupted | JobState::Failed)
        );
        if autotagger::schedule_due(&state.prefs.tagger, now)
            && !active
            && !pending
            && !state.actions.worker_in_flight
            && !state.tagger_panel.starting()
        {
            state.prefs.tagger.last_scheduled = autotagger::today(now);
            state.save_prefs();
            let run = Run::Pass {
                kind: PassKind::Image,
                new: true,
                scope: Scope::New,
                limit: 0,
            };
            state.tagger_panel.chain_videos = state.prefs.tagger.schedule_videos;
            state.start_tagger(install, run);
            state.status_toast = Some("Starting the nightly autotagger pass".to_string());
            changed = true;
        }
    }
    changed
}

// ── Small widgets ────────────────────────────────────────────────────────────────────────────

fn pill(
    key: impl Into<String>,
    label: &str,
    glyph: Option<&'static rune::Icon>,
    primary: bool,
    enabled: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let mut r = row()
        .key(key.into())
        .h(28.0)
        .px(11.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(7.0)
        .continuous_corners()
        .role("button")
        .label(label.to_string())
        .focusable(enabled)
        .disabled(!enabled)
        .fill(if primary && enabled {
            theme.accent_fill
        } else {
            theme.ctl
        })
        .border(
            1.0,
            if primary && enabled {
                theme.accent
            } else {
                theme.border
            },
        );
    // Rune's disabled flag removes keyboard focus but still dispatches pointer presses.
    if enabled {
        r = r
            .press_scale(0.96)
            .hover_fill(if primary {
                theme.accent_fill
            } else {
                theme.ctl_strong
            })
            .on_press(on_press);
    }
    let ink = if enabled {
        if primary {
            Color::WHITE
        } else {
            theme.text_primary
        }
    } else {
        theme.text_tertiary
    };
    if let Some(g) = glyph {
        r = r.child(icon(g, 13.0).color(ink));
    }
    r.child(text(label.to_string()).font(TYPE_META_MEDIUM).color(ink))
}

fn chip(label: &str, color: Color, theme: &PhoenixTheme) -> El {
    row()
        .h(20.0)
        .px(8.0)
        .center()
        .radius(10.0)
        .fill(with_alpha(color, if theme.dark { 0.18 } else { 0.16 }))
        .child(
            text(label.to_string())
                .font(TYPE_MICRO_SEMIBOLD)
                .color(color),
        )
}

fn progress_bar(fraction: Option<f32>, color: Color, theme: &PhoenixTheme) -> El {
    let track = row()
        .w_full()
        .h(6.0)
        .radius(3.0)
        .fill(theme.ctl_strong)
        .clip_rounded(3.0);
    match fraction {
        Some(f) => track
            .child(el().grow(f.max(0.001)).h(6.0).fill(color))
            .child(el().grow((1.0 - f).max(0.001)).h(6.0)),
        // Unknown total: a short fixed segment instead of a number that would be a lie.
        None => track
            .child(el().grow(0.25).h(6.0).fill(with_alpha(color, 0.55)))
            .child(el().grow(0.75).h(6.0)),
    }
}

fn stepper(
    key: String,
    value: String,
    theme: &PhoenixTheme,
    minus: impl Fn(&mut DesktopState) + 'static,
    plus: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let button = |k: String, g: &'static rune::Icon, label: &'static str| {
        el().key(k)
            .size(24.0, 24.0)
            .radius(6.0)
            .center()
            .role("button")
            .label(label)
            .focusable(true)
            .press_scale(0.94)
            .fill(theme.ctl)
            .hover_fill(theme.ctl_strong)
            .border(1.0, theme.border)
            .child(icon(g, 12.0).color(theme.text_secondary))
    };
    row()
        .gap(4.0)
        .center_y()
        .child(button(format!("{key}-minus"), &assets::MINUS, "Lower").on_press(minus))
        .child(
            el().w(58.0).center().child(
                text(value)
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_primary),
            ),
        )
        .child(button(format!("{key}-plus"), &assets::PLUS, "Raise").on_press(plus))
}

fn field(
    edit: &TextEdit,
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    theme: &PhoenixTheme,
    on_edit: fn(&mut DesktopState) -> &mut TextEdit,
) -> El {
    row()
        .h(28.0)
        .px(8.0)
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .radius(7.0)
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .child(
            text_input(edit, TYPE_MICRO.mono())
                .key(key)
                .label(label)
                .single_line()
                .h(24.0)
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .placeholder(placeholder, theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(on_edit),
        )
}

fn note(msg: &str, color: Color) -> El {
    row()
        .w_full()
        .gap(6.0)
        .items_start()
        .child(icon(&assets::INFO_CIRCLE, 13.0).color(color))
        .child(
            text(msg.to_string())
                .font(TYPE_META)
                .color(color)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        )
}

fn hint(msg: &str, theme: &PhoenixTheme) -> El {
    text(msg.to_string())
        .font(TYPE_META)
        .color(theme.text_tertiary)
        .w_full()
        .wrap()
}

fn state_color(s: JobState, theme: &PhoenixTheme) -> Color {
    match s {
        JobState::Running | JobState::Stopping => theme.accent,
        JobState::Succeeded => success(theme),
        JobState::Paused | JobState::Interrupted | JobState::Cancelled => warning(theme),
        JobState::Failed => failure(theme),
    }
}

/// The label shows whole seconds until one hour, then whole minutes.
fn clock_tick(start: i64, now: i64) -> (u64, std::time::Duration) {
    let elapsed = now.saturating_sub(start).max(0) as u64;
    let step = if elapsed < 3_600_000 { 1_000 } else { 60_000 };
    (
        elapsed / step * (step / 1_000),
        std::time::Duration::from_millis(step - elapsed % step),
    )
}

fn elapsed_text(r: &plugin_jobs::JobRecord) -> String {
    let end = if r.state.is_active() {
        now_ms()
    } else {
        r.ended_ms.unwrap_or_else(now_ms)
    };
    plugin_jobs::format_duration(clock_tick(r.started_ms, end).0)
}

/// One-line status of a job for the popover.
fn status_line(snap: &Option<JobSnapshot>, install_ready: Option<bool>) -> String {
    match snap {
        Some(s) if s.record.state.is_active() => {
            let p = &s.record.progress;
            let stage = if p.stage.is_empty() {
                "starting".to_string()
            } else {
                p.stage.clone()
            };
            match p.fraction() {
                Some(f) => format!("{} · {stage} {:.0}%", s.record.state.label(), f * 100.0),
                None => format!("{} · {stage}", s.record.state.label()),
            }
        }
        Some(s) => format!("{} · {}", s.record.state.label(), s.record.spec.label),
        None => match install_ready {
            Some(false) => "Not set up".to_string(),
            _ => "Idle".to_string(),
        },
    }
}

// ── The Plugins popover ──────────────────────────────────────────────────────────────────────

pub fn runner_popover(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let anchor = if state.sidebar_collapsed {
        "header-plugins"
    } else {
        "sidebar-plugins"
    };
    let mut list = col()
        .key("runner-popover")
        .w(300.0)
        .padding(6.0)
        .gap(2.0)
        .radius(10.0)
        .continuous_corners()
        .fill(theme.menu_surface())
        .backdrop_blur(20.0)
        .border(1.0, theme.border)
        .shadow(10.0, 28.0, shadow_color(theme))
        .anchored_fit(
            anchor,
            Side::Bottom,
            if state.sidebar_collapsed {
                Align::End
            } else {
                Align::Start
            },
            6.0,
        )
        .modal(true, |s: &mut DesktopState| s.runner_popover_open = false)
        .child(
            text("RUN A PLUGIN")
                .px(8.0)
                .py(4.0)
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    let runnable = plugins::runnable_plugins(state);
    let mgr = plugin_jobs::global();
    for p in &runnable {
        let snap = mgr.snapshot_tail(&p.id, 0);
        let running = snap.as_ref().is_some_and(|s| s.record.state.is_active());
        let id = p.id.clone();
        let (title, detail, glyph) = if id == crate::funscript::PLUGIN_ID {
            (
                "Funscript devices",
                "Handy, Intiface and timing".to_string(),
                &assets::BOLT,
            )
        } else if id == crate::prompt_tags::PLUGIN_ID {
            (
                "Review prompt tags…",
                "ComfyUI and Automatic1111".to_string(),
                &assets::TAG_ICON,
            )
        } else {
            (p.name.as_str(), status_line(&snap, None), &assets::PUZZLE)
        };
        let mut line = col()
            .grow(1.0)
            .min_w(0.0)
            .gap(3.0)
            .child(
                text(title.to_string())
                    .font(TYPE_CONTROL_MEDIUM)
                    .color(theme.text_primary)
                    .truncate(),
            )
            .child(
                text(detail)
                    .font(TYPE_META)
                    .color(if running {
                        theme.accent
                    } else {
                        theme.text_tertiary
                    })
                    .truncate(),
            );
        if running {
            line = line.child(progress_bar(
                snap.as_ref().and_then(|s| s.record.progress.fraction()),
                theme.accent,
                theme,
            ));
        }
        list = list.child(
            row()
                .key(format!("runner-plugin-{}", p.id))
                .w_full()
                .px(8.0)
                .py(7.0)
                .gap(10.0)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .items_center()
                .role("button")
                .label(format!("Open {title}"))
                .focusable(true)
                .press_scale(0.98)
                .hover_fill(theme.hover)
                .child(icon(glyph, 16.0).color(theme.accent))
                .child(line)
                .child(icon(&assets::CARET_RIGHT, 12.0).color(theme.text_tertiary))
                .on_press(move |s: &mut DesktopState| s.open_runner_panel(&id)),
        );
    }
    if runnable.is_empty() {
        let empty_msg = if plugins::discover_plugins().is_empty() {
            "No plugins installed yet. Open Manage plugins… to install from the Plugin Store."
        } else {
            "No enabled plugin has a panel."
        };
        list = list.child(
            text(empty_msg)
                .px(8.0)
                .py(8.0)
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .wrap(),
        );
    }
    list.child(el().w_full().h(1.0).fill(theme.border).my(4.0))
        .child(
            row()
                .key("runner-manage")
                .w_full()
                .h(28.0)
                .px(8.0)
                .gap(8.0)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .role("button")
                .label("Manage plugins")
                .focusable(true)
                .hover_fill(theme.hover)
                .child(icon(&assets::SETTINGS_GEAR, 13.0).color(theme.text_secondary))
                .child(
                    text("Manage plugins…")
                        .font(TYPE_META_MEDIUM)
                        .color(theme.text_secondary),
                )
                .on_press(|s: &mut DesktopState| {
                    s.runner_popover_open = false;
                    s.open_settings(SettingsTab::Plugins);
                }),
        )
}

/// The badge number of the Plugins button: running jobs when there are any, else the plugins with a panel.
pub fn badge(state: &DesktopState) -> (usize, bool) {
    let (runnable, running) = state.runner_badge();
    if running > 0 {
        (running, true)
    } else {
        (runnable, false)
    }
}

// ── The runner panel ─────────────────────────────────────────────────────────────────────────

fn close_panel(s: &mut DesktopState) {
    s.close_runner_panel();
}

pub fn runner_panel_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    let (window_w, window_h) = cx.window_size();
    let width = PANEL_WIDTH.min((window_w - 2.0 * WINDOW_MARGIN).max(360.0));
    let max_h = (window_h - 2.0 * WINDOW_MARGIN).max(320.0);
    let body_h = (max_h - 118.0).max(160.0);
    let id = state.runner_panel.clone().unwrap_or_default();
    let (title, body) = if id == autotagger::PLUGIN_ID
        && plugins::is_plugin_enabled(state, autotagger::PLUGIN_ID)
    {
        ("Autotagger", tagger_body(state, theme, body_h))
    } else if id == crate::funscript::PLUGIN_ID && crate::funscript::enabled(state) {
        (
            "Funscript devices",
            scroll_body("funscript-settings-scroll", body_h)
                .child(crate::funscript::ui::settings_card(state, theme)),
        )
    } else {
        let plugin = plugins::discover_plugins()
            .iter()
            .find(|p| p.id == id)
            .cloned();
        match plugin {
            Some(p) => ("Plugin", generic_body(state, &p, theme)),
            None => (
                "Plugin",
                col().child(hint("This plugin is no longer installed.", theme)),
            ),
        }
    };
    let panel = modal_panel("runner-panel", width, theme, close_panel)
        .max_h(max_h)
        .child(modal_header(
            "runner-header",
            "runner-close",
            &assets::PUZZLE,
            title,
            theme,
            close_panel,
        ))
        .child(body);
    modal_scrim("runner-scrim", theme, close_panel, panel)
}

fn scroll_body(key: &'static str, max_h: f32) -> El {
    col()
        .key(key)
        .w_full()
        .min_h(0.0)
        .max_h(max_h)
        .padding(14.0)
        .gap(12.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(22.0)
}

// ── Job card (shared by both panels) ─────────────────────────────────────────────────────────

fn job_card(state: &DesktopState, snap: &JobSnapshot, theme: &PhoenixTheme) -> El {
    let r = &snap.record;
    let p = &r.progress;
    let color = state_color(r.state, theme);
    let id = r.spec.plugin_id.clone();
    let mut head = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(chip(r.state.label(), color, theme))
        .child(
            text(r.spec.label.clone())
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(elapsed_text(r))
                .font(TYPE_META_TABULAR)
                .color(theme.text_tertiary),
        );
    if r.runs > 1 {
        head = head.child(
            text(format!("run {}", r.runs))
                .font(TYPE_META)
                .color(theme.text_tertiary),
        );
    }
    let mut detail = Vec::new();
    if !p.stage.is_empty() {
        let mut s = if p.stage_count > 0 && p.stage_index > 0 {
            format!("Stage {} of {}: {}", p.stage_index, p.stage_count, p.stage)
        } else {
            format!("Stage: {}", p.stage)
        };
        if !p.part.is_empty() {
            s.push_str(&format!(" ({})", p.part));
        }
        detail.push(s);
    }
    if p.total > 0 {
        detail.push(format!("{} of {}", p.done, p.total));
    }
    if p.rate > 0.0 {
        detail.push(format!("{:.1}/s", p.rate));
    }
    if let (true, Some(eta)) = (r.state == JobState::Running, p.eta_secs) {
        detail.push(format!("about {} left", plugin_jobs::format_duration(eta)));
    }
    let mut c = card(theme)
        .key("runner-job")
        .instant_changes()
        .gap(8.0)
        .child(head.key("runner-job-header"));
    if r.state.is_active() || p.total > 0 {
        c = c.child(progress_bar(p.fraction(), color, theme).key("runner-job-progress"));
    }
    if !detail.is_empty() {
        c = c.child(
            text(detail.join("  ·  "))
                .key("runner-job-stage")
                .font(TYPE_META_TABULAR)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        );
    }
    if !p.message.is_empty() && !matches!(r.state, JobState::Running | JobState::Cancelled) {
        c = c.child(
            note(
                &p.message,
                if r.state == JobState::Failed {
                    failure(theme)
                } else {
                    theme.text_secondary
                },
            )
            .key("runner-job-message"),
        );
    }
    let mut actions = row().key("runner-job-actions").gap(8.0).center_y();
    let busy = r.state.is_active();
    if r.state == JobState::Running && r.spec.resume_args.is_some() {
        let i = id.clone();
        actions = actions.child(pill(
            "runner-pause",
            "Pause",
            Some(&assets::PAUSE_FILLED),
            false,
            true,
            theme,
            move |_s: &mut DesktopState| {
                let _ = plugin_jobs::global().pause(&i);
            },
        ));
    }
    if matches!(
        r.state,
        JobState::Paused | JobState::Interrupted | JobState::Failed
    ) && r.spec.resume_args.is_some()
    {
        let record = r.clone();
        actions = actions.child(pill(
            "runner-resume",
            "Resume",
            Some(&assets::PLAY_FILLED),
            true,
            !state.tagger_panel.starting(),
            theme,
            move |s: &mut DesktopState| {
                let install = s.tagger_install();
                if record.spec.plugin_id == autotagger::PLUGIN_ID {
                    if s.reject_if_item_edit_blocked("resume the autotagger") {
                        return;
                    }
                    let library = s
                        .live_library
                        .as_ref()
                        .and_then(|l| l.library_root.as_deref());
                    if !plugins::is_plugin_enabled(s, autotagger::PLUGIN_ID)
                        || !autotagger::same_context(&record.spec, &install, library)
                    {
                        s.tagger_panel.notice = Some((
                            false,
                            "Resume with the original library and tagger installation enabled."
                                .into(),
                        ));
                        return;
                    }
                }
                s.tagger_panel
                    .begin_resume(install, record.clone(), s.waker.clone());
            },
        ));
    }
    let saved_selection = autotagger::pending_selection(r);
    if busy || saved_selection || matches!(r.state, JobState::Paused | JobState::Interrupted) {
        let i = id.clone();
        actions = actions.child(pill(
            "runner-cancel",
            if busy { "Cancel" } else { "Discard" },
            Some(&assets::X_MARK),
            false,
            r.state != JobState::Stopping,
            theme,
            move |s: &mut DesktopState| match plugin_jobs::global().cancel(&i) {
                Ok(()) if saved_selection => s.tagger_panel.notice = None,
                Ok(()) => {}
                Err(e) => s.tagger_panel.notice = Some((false, e)),
            },
        ));
    }
    if !busy
        && !saved_selection
        && matches!(
            r.state,
            JobState::Succeeded | JobState::Failed | JobState::Cancelled
        )
    {
        let i = id.clone();
        actions = actions.child(pill(
            "runner-dismiss",
            "Clear",
            None,
            false,
            true,
            theme,
            move |_s: &mut DesktopState| plugin_jobs::global().dismiss(&i),
        ));
    }
    let log_open = state.runner_log_open;
    actions = actions.child(el().grow(1.0)).child(pill(
        "runner-log-toggle",
        if log_open { "Hide log" } else { "Show log" },
        Some(&assets::TERMINAL),
        false,
        true,
        theme,
        |s: &mut DesktopState| s.runner_log_open = !s.runner_log_open,
    ));
    c = c.child(actions);
    if log_open {
        let tail = &snap.log_tail;
        let mut log = col()
            .key("runner-log")
            .w_full()
            .padding(8.0)
            .gap(1.0)
            .radius(7.0)
            .fill(theme.sidebar)
            .border(1.0, theme.border);
        if tail.is_empty() {
            log = log.child(
                text("No output yet.")
                    .font(TYPE_MICRO.mono())
                    .color(theme.text_tertiary),
            );
        }
        for l in tail {
            log = log.child(
                text(l.clone())
                    .font(TYPE_MICRO.mono())
                    .color(theme.text_secondary)
                    .w_full()
                    .truncate(),
            );
        }
        c = c.child(log);
    }
    c
}

// ── Generic plugin panel ─────────────────────────────────────────────────────────────────────

fn generic_body(state: &DesktopState, plugin: &PluginManifest, theme: &PhoenixTheme) -> El {
    let mut body = col()
        .w_full()
        .padding(14.0)
        .gap(12.0)
        .child(
            text(plugin.name.clone())
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary),
        )
        .child(hint(&plugin.description, theme));
    let snap = plugin_jobs::global().snapshot_tail(
        &plugin.id,
        if state.runner_log_open { LOG_LINES } else { 0 },
    );
    let active = snap.as_ref().is_some_and(|s| s.record.state.is_active());
    let mut actions = card(theme).key("runner-generic-actions");
    let mut any = false;
    for a in plugin.actions.iter().filter(|a| !a.command.is_empty()) {
        any = true;
        let (pid, aid, label) = (plugin.id.clone(), a.id.clone(), a.label.clone());
        let command = a.command.clone();
        let cwd = plugin.root_dir.clone();
        actions = actions.child(
            row()
                .w_full()
                .gap(12.0)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(a.label.clone())
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary),
                        )
                        .child(hint(&a.description, theme)),
                )
                .child(pill(
                    format!("runner-action-{}", a.id),
                    "Run",
                    Some(&assets::PLAY_FILLED),
                    true,
                    !active,
                    theme,
                    move |s: &mut DesktopState| {
                        let mut spec = JobSpec::new(
                            &pid,
                            &format!("action:{aid}"),
                            &label,
                            &command[0],
                            command[1..].to_vec(),
                        );
                        if let Some(dir) = &cwd {
                            spec.cwd = dir.clone();
                        }
                        let wake = s.waker.clone();
                        s.tagger_panel.begin_spec(spec, wake);
                    },
                )),
        );
    }
    if !any {
        actions = actions.child(hint(
            "This plugin declares a panel but no command to run.",
            theme,
        ));
    }
    body = body.child(actions);
    if let Some((ok, msg)) = &state.tagger_panel.notice {
        body = body.child(
            note(msg, if *ok { success(theme) } else { failure(theme) }).key("runner-notice"),
        );
    }
    if let Some(s) = snap {
        body = body.child(job_card(state, &s, theme));
    }
    body
}

// ── The Autotagger panel ─────────────────────────────────────────────────────────────────────

fn set_tab(s: &mut DesktopState, tab: Tab) {
    s.tagger_panel.tab = tab;
    s.tagger_panel.notice = None;
}

fn tagger_body(state: &DesktopState, theme: &PhoenixTheme, body_h: f32) -> El {
    let panel = &state.tagger_panel;
    let mut tabs = row()
        .key("tagger-tabs")
        .w_full()
        .px(14.0)
        .py(8.0)
        .gap(6.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border);
    for tab in Tab::ALL {
        let on = panel.tab == tab;
        tabs = tabs.child(
            el().key(format!("tagger-tab-{}", tab.label()))
                .h(26.0)
                .px(11.0)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .center()
                .role("button")
                .label(tab.label())
                .focusable(true)
                .checked(on)
                .fill(if on { theme.selrow } else { Color::TRANSPARENT })
                .hover_fill(if on { theme.selrow } else { theme.hover })
                .on_press(move |s: &mut DesktopState| set_tab(s, tab))
                .child(text(tab.label()).font(TYPE_META_MEDIUM).color(if on {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })),
        );
    }
    let content = match panel.tab {
        Tab::Run => run_tab(state, theme),
        Tab::Thresholds => thresholds_tab(state, theme),
        Tab::Labels => labels_tab(state, theme),
        Tab::Folders => folders_tab(state, theme),
        Tab::Models => models_tab(state, theme),
    };
    // A scope or job change can insert several rows at once. Keep controls in
    // their new hit boxes immediately, without fading old rows over new ones.
    let mut body = scroll_body("tagger-body", body_h - 44.0).instant_changes();
    if let Some((ok, msg)) = &panel.notice {
        body = body.child(
            note(msg, if *ok { success(theme) } else { failure(theme) }).key("tagger-notice"),
        );
    }
    col().w_full().child(tabs).child(body.child(content))
}

fn status_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let panel = &state.tagger_panel;
    let install = state.tagger_install();
    let status = panel.probe.as_ref().map(|p| p.status);
    let (label, color) = match status {
        Some(InstallStatus::Ready) => ("Ready", success(theme)),
        Some(InstallStatus::NeedsEnv) => ("Needs setup", warning(theme)),
        Some(InstallStatus::Missing) => ("Not installed", failure(theme)),
        None => ("Checking…", theme.text_tertiary),
    };
    let mut c = card(theme).key("tagger-install").child(
        row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(
                text("Tagger install")
                    .font(TYPE_SUBHEAD)
                    .color(theme.text_primary)
                    .grow(1.0),
            )
            .child(chip(label, color, theme)),
    );
    c = c.child(
        row()
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(field(
                &panel.install_edit,
                "tagger-install-input",
                "Tagger install folder",
                "D:\\Suzaku\\autotag",
                theme,
                |s| &mut s.tagger_panel.install_edit,
            ))
            .child(pill(
                "tagger-install-apply",
                "Use this folder",
                None,
                false,
                true,
                theme,
                |s: &mut DesktopState| {
                    let dir = s.tagger_panel.install_edit.text.trim().to_string();
                    s.prefs.tagger.install_dir =
                        if dir == autotagger::default_install_dir().to_string_lossy() {
                            String::new()
                        } else {
                            dir
                        };
                    s.save_prefs();
                    let install = s.tagger_install();
                    let wake = s.waker.clone();
                    s.tagger_panel.loaded = None;
                    s.tagger_panel.probe = None;
                    s.tagger_panel.rollback = RollbackStep::Idle;
                    s.tagger_panel.begin_probe(install.clone(), wake.clone());
                    s.tagger_panel.begin_load(install, wake);
                },
            )),
    );
    match status {
        Some(InstallStatus::Missing) => {
            c = c.child(hint(&format!("No tagger code at {}. Put the tagger's repository there (its src folder holds run.cmd and eagle-autotag), or point this at the folder it is in.", install.root.display()), theme));
        }
        Some(InstallStatus::NeedsEnv) => {
            c = c.child(hint("The tagger's code is here but its python environment is not. Setup creates it with the tagger's setup_env.ps1 (needs uv and Python 3.13, downloads several GB of packages).", theme));
            let busy = plugin_jobs::global()
                .inspect(autotagger::PLUGIN_ID, |r| r.state.is_active())
                .unwrap_or(false);
            c = c.child(pill(
                "tagger-setup",
                "Set up environment",
                Some(&assets::SPARKLE),
                true,
                cfg!(windows) && !busy,
                theme,
                move |s: &mut DesktopState| {
                    let install = s.tagger_install();
                    s.start_tagger(install, Run::Setup);
                },
            ));
            if !cfg!(windows) {
                c = c.child(hint("The setup script is a Windows PowerShell script; run it on the machine that has the tagger.", theme));
            }
        }
        Some(InstallStatus::Ready) => {
            if let Some(p) = &panel.probe
                && !p.runner_interface
            {
                c = c.child(note(
                    "Update the tagger to limit a pass, pause between stages or edit thresholds.",
                    warning(theme),
                ));
            }
        }
        None => {}
    }
    c
}

fn item_limit(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    if raw.is_empty() {
        Some(0)
    } else {
        raw.parse().ok().filter(|n| *n > 0)
    }
}

fn run_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let panel = &state.tagger_panel;
    let install = state.tagger_install();
    let mut tab = col()
        .key("tagger-run-content")
        .w_full()
        .gap(12.0)
        .child(status_card(state, theme));
    let snap = plugin_jobs::global().snapshot_tail(
        autotagger::PLUGIN_ID,
        if state.runner_log_open { LOG_LINES } else { 0 },
    );
    let pending_selection = snap
        .as_ref()
        .is_some_and(|s| autotagger::pending_selection(&s.record));
    let active = panel.starting()
        || pending_selection
        || snap.as_ref().is_some_and(|s| s.record.state.is_active());
    if let Some(s) = &snap {
        tab = tab.child(job_card(state, s, theme));
    }
    if panel.starting() {
        tab = tab.child(hint("Preparing the job…", theme).key("tagger-pending"));
    } else if pending_selection {
        tab = tab.child(
            hint(
                "Resume or discard the saved selection before starting another job.",
                theme,
            )
            .key("tagger-pending"),
        );
    }
    let probe = panel.probe.as_ref().filter(|p| p.install == install);
    let ready = probe.is_some_and(|p| p.status == InstallStatus::Ready);
    if !ready {
        return tab;
    }
    let runner = probe.is_some_and(|p| p.runner_interface);

    // Start a run.
    let selection = panel.scope == ScopeKind::Selection;
    let count = state.selection_count();
    let summary = match panel.scope {
        ScopeKind::New => "All eligible files in this library.".into(),
        ScopeKind::Folder => "Includes subfolders.".into(),
        ScopeKind::Search => "Only files matching this search.".into(),
        ScopeKind::Selection if count == 0 => "Select files in the library to start.".into(),
        ScopeKind::Selection if count == 1 => "1 file selected".into(),
        ScopeKind::Selection => format!(
            "{} files selected",
            crate::sidebar::format_count(count as u32)
        ),
    };
    let mut start = card(theme).key("tagger-start").child(
        text("Tag files")
            .font(TYPE_SUBHEAD)
            .color(theme.text_primary),
    );
    start = start.child(hint("Files must be in a folder and unchanged for 30 minutes. The tagger skips files it already processed.", theme));
    start = start.child(setting_row(
        "What to tag",
        &summary,
        segmented_control(
            "tagger-scope",
            panel.scope,
            &[
                ("New items", ScopeKind::New),
                ("Selection", ScopeKind::Selection),
                ("Folder", ScopeKind::Folder),
                ("Search", ScopeKind::Search),
            ],
            theme,
            |s, k| {
                s.tagger_panel.scope = k;
                s.tagger_panel.notice = None;
            },
        ),
        theme,
    ));
    if selection {
        if !probe.is_some_and(|p| p.selection_images && p.selection_videos) {
            start = start.child(
                note(
                    "Update the Autotagger to use Selection for both images and videos.",
                    warning(theme),
                )
                .key("tagger-selection-warning"),
            );
        }
    } else if panel.scope != ScopeKind::New {
        let (ph, lab) = if panel.scope == ScopeKind::Folder {
            ("Folder name, e.g. Kyoto 2025", "Folder to tag")
        } else {
            (
                "A Suzaku search, e.g. tag:cosplay rating:>=3",
                "Search to tag",
            )
        };
        let mut r = row().w_full().gap(ui::GAP_ROW).center_y().child(field(
            &panel.scope_edit,
            "tagger-scope-input",
            lab,
            ph,
            theme,
            |s| &mut s.tagger_panel.scope_edit,
        ));
        if panel.scope == ScopeKind::Folder {
            r = r.child(pill(
                "tagger-scope-current",
                "Use open folder",
                Some(&assets::FOLDER_OPEN),
                false,
                state.active_folder.is_some(),
                theme,
                |s: &mut DesktopState| {
                    if let Some(f) = s.active_folder.and_then(|id| s.folder(id)) {
                        s.tagger_panel.scope_edit = TextEdit::new(&f.name);
                    }
                },
            ));
        }
        start = start.child(r.key("tagger-scope-row"));
    }
    start = start.child(
        row()
            .key("tagger-limit-row")
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(text("Limit to").font(TYPE_META).color(theme.text_secondary))
            .child(
                row()
                    .w(90.0)
                    .h(28.0)
                    .px(8.0)
                    .center_y()
                    .radius(7.0)
                    .fill(theme.sidebar)
                    .border(1.0, theme.border)
                    .child(
                        text_input(&panel.limit_edit, TYPE_MICRO.mono())
                            .key("tagger-limit-input")
                            .label("Maximum number of items")
                            .single_line()
                            .max_len(7)
                            .h(24.0)
                            .align_y(Align::Center)
                            .grow(1.0)
                            .min_w(0.0)
                            .fill(Color::TRANSPARENT)
                            .focusable(true)
                            .placeholder("all", theme.text_tertiary)
                            .color(theme.text_primary)
                            .caret_color(theme.accent)
                            .on_edit(|s: &mut DesktopState| &mut s.tagger_panel.limit_edit),
                    ),
            )
            .child(
                text("items · Leave blank for all matches.")
                    .font(TYPE_META)
                    .color(theme.text_tertiary)
                    .min_w(0.0)
                    .shrink()
                    .wrap(),
            ),
    );
    let limit = item_limit(&panel.limit_edit.text);
    if limit.is_none() {
        start = start.child(
            note(
                "Enter a positive whole number or leave the limit blank.",
                failure(theme),
            )
            .key("tagger-limit-error"),
        );
    }
    let can_start = !active && limit.is_some();
    let writable = !state.prefs.read_only_mode && !state.actions.worker_in_flight;
    let scope_ready = match panel.scope {
        ScopeKind::New => true,
        ScopeKind::Selection => runner && count > 0,
        ScopeKind::Folder | ScopeKind::Search => runner && !panel.scope_edit.text.trim().is_empty(),
    };
    let limit = limit.unwrap_or(0);
    let mut buttons = row().w_full().flex_wrap().gap(8.0);
    for (kind, label) in [(PassKind::Image, "images"), (PassKind::Video, "videos")] {
        let state_of = probe
            .map(|p| {
                if kind == PassKind::Image {
                    p.image_pass.clone()
                } else {
                    p.video_pass.clone()
                }
            })
            .unwrap_or(PassState::None);
        let saved_job = snap
            .as_ref()
            .is_some_and(|s| s.record.spec.kind == kind.key());
        let saved_selection = probe
            .and_then(|p| p.history.last.get(kind.key()))
            .is_some_and(|w| w.selection);
        if let PassState::InProgress(done) = &state_of
            && done.iter().any(|s| s == "list")
            && !saved_job
            && !saved_selection
        {
            let i2 = install.clone();
            buttons = buttons.child(pill(
                format!("tagger-continue-{label}"),
                &format!(
                    "Continue {label} ({} stage{} done)",
                    done.len(),
                    if done.len() == 1 { "" } else { "s" }
                ),
                Some(&assets::PLAY_FILLED),
                true,
                !active && writable,
                theme,
                move |s: &mut DesktopState| {
                    s.start_tagger(
                        i2.clone(),
                        Run::Pass {
                            kind,
                            new: false,
                            scope: Scope::New,
                            limit: 0,
                        },
                    );
                },
            ));
        }
        let i2 = install.clone();
        let supported = !selection
            || probe.is_some_and(|p| {
                if kind == PassKind::Image {
                    p.selection_images
                } else {
                    p.selection_videos
                }
            });
        let in_progress = matches!(state_of, PassState::InProgress(_));
        let lbl = if in_progress {
            format!("Start {label} over")
        } else {
            format!("Tag {label}")
        };
        buttons = buttons.child(pill(
            format!("tagger-start-{label}"),
            &lbl,
            Some(&assets::SPARKLE),
            !in_progress,
            can_start && writable && scope_ready && supported,
            theme,
            move |s: &mut DesktopState| {
                s.start_pass(i2.clone(), kind);
            },
        ));
    }
    start = start.child(buttons.key("tagger-pass-buttons"));
    if selection && count > 0 {
        start = start.child(
            hint(
                "Resume keeps the original selection, even if you select other files later.",
                theme,
            )
            .key("tagger-selection-hint"),
        );
    }
    let i3 = install.clone();
    let count = panel.dry_count;
    start = start
        .child(
            el().key("tagger-sample-divider")
                .w_full()
                .h(1.0)
                .fill(theme.border),
        )
        .child(
            setting_row(
                "Library sample",
                &format!(
                    "Preview tags for {count} images from across the library. No tags are saved."
                ),
                pill(
                    "tagger-dry",
                    "Dry run",
                    Some(&assets::SEARCH),
                    false,
                    !active,
                    theme,
                    move |s: &mut DesktopState| {
                        s.start_tagger(i3.clone(), Run::Dry { count });
                    },
                ),
                theme,
            )
            .key("tagger-sample"),
        );
    tab = tab.child(start);

    // Malformation.
    let tag = panel.malform_tag_edit.text.clone();
    let write = panel.malform_write;
    let i4 = install.clone();
    tab = tab.child(
        card(theme)
            .key("tagger-malform")
            .child(text("Malformation check").font(TYPE_SUBHEAD).color(theme.text_primary))
            .child(hint("Check images with a confirmed tag. The item limit includes saved scores. Only clone detection is calibrated by default.", theme))
            .child(row().w_full().gap(ui::GAP_ROW).center_y().child(field(&panel.malform_tag_edit, "tagger-malform-tag-input", "Tag whose items are checked", "Tag name", theme, |s| &mut s.tagger_panel.malform_tag_edit)))
            .child(setting_row("Suggest tags for review", "When off, scores stay in the tagger.", toggle_switch("tagger-malform-write", "Suggest tags for review", write, theme, |s| s.tagger_panel.malform_write = !s.tagger_panel.malform_write), theme))
            .child(pill("tagger-malform-run", "Check", Some(&assets::SEARCH), false, can_start && !tag.trim().is_empty(), theme, move |s: &mut DesktopState| {
                s.start_tagger(i4.clone(), Run::Malform { tag: tag.clone(), limit, write });
            })),
    );

    // Rollback.
    tab = tab.child(rollback_card(state, probe, active, &install, theme));
    // Schedule.
    tab.child(schedule_card(state, theme))
}

fn rollback_card(
    state: &DesktopState,
    probe: Option<&Probe>,
    active: bool,
    install: &Install,
    theme: &PhoenixTheme,
) -> El {
    let panel = &state.tagger_panel;
    let mut c = card(theme).key("tagger-rollback").child(
        text("Roll back")
            .font(TYPE_SUBHEAD)
            .color(theme.text_primary),
    );
    c = c.child(hint("Removes the tags the tagger added in its last pass, using its ledger. Tags it did not add are never touched. You see how many items and tags are affected before anything changes.", theme));
    let history = probe.map(|p| p.history.clone()).unwrap_or_default();
    for kind in [PassKind::Image, PassKind::Video, PassKind::Malform] {
        let Some(w) = history.last.get(kind.key()) else {
            continue;
        };
        let when = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(ms)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default()
        };
        let ended = w.end_ms;
        let line = match ended {
            Some(e) => format!(
                "Last {} pass: {} to {}",
                kind.key(),
                when(w.start_ms),
                when(e)
            ),
            None => format!(
                "Last {} pass: started {} (still running)",
                kind.key(),
                when(w.start_ms)
            ),
        };
        let mut r = row().w_full().gap(ui::GAP_ROW).center_y().child(
            text(line)
                .font(TYPE_META)
                .color(theme.text_secondary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
        let library = state
            .live_library
            .as_ref()
            .and_then(|l| l.library_root.as_ref());
        let current = library.is_some()
            && w.library.as_ref() == library
            && probe.is_some_and(|p| p.install == *install);
        match (&panel.rollback, ended) {
            _ if !current => {
                r = r.child(
                    text("Open the original library to roll back")
                        .font(TYPE_META)
                        .color(theme.text_tertiary),
                );
            }
            (
                RollbackStep::Ready {
                    target,
                    items,
                    tags,
                    ..
                },
                Some(_),
            ) if target.kind == kind && &target.window == w && &target.install == install => {
                let (i2, start, end) =
                    (install.clone(), w.start_ms, w.end_ms.unwrap_or(w.start_ms));
                r = r
                    .child(
                        text(format!("{items} items, {tags} tags"))
                            .font(TYPE_META_MEDIUM)
                            .color(theme.text_primary),
                    )
                    .child(pill(
                        format!("tagger-rollback-go-{}", kind.key()),
                        "Remove them",
                        Some(&assets::TRASH),
                        true,
                        !active && *tags > 0,
                        theme,
                        move |s: &mut DesktopState| {
                            s.start_tagger(
                                i2.clone(),
                                Run::Rollback {
                                    kind,
                                    since_ms: start,
                                    until_ms: end,
                                    dry: false,
                                },
                            );
                        },
                    ))
                    .child(pill(
                        format!("tagger-rollback-cancel-{}", kind.key()),
                        "Keep",
                        None,
                        false,
                        true,
                        theme,
                        |s: &mut DesktopState| s.tagger_panel.rollback = RollbackStep::Idle,
                    ));
            }
            (RollbackStep::Previewing { target, .. }, _)
                if target.kind == kind && &target.window == w && &target.install == install =>
            {
                r = r.child(text("Counting…").font(TYPE_META).color(theme.text_tertiary));
            }
            (_, Some(end)) => {
                let (i2, start) = (install.clone(), w.start_ms);
                r = r.child(pill(
                    format!("tagger-rollback-preview-{}", kind.key()),
                    "Preview rollback",
                    Some(&assets::UNDO),
                    false,
                    !active,
                    theme,
                    move |s: &mut DesktopState| {
                        s.start_tagger(
                            i2.clone(),
                            Run::Rollback {
                                kind,
                                since_ms: start,
                                until_ms: end,
                                dry: true,
                            },
                        );
                    },
                ));
            }
            (_, None) => {}
        }
        c = c.child(r);
    }
    if history.last.is_empty() {
        c = c.child(hint(
            "Nothing to roll back yet: no pass has run from this app.",
            theme,
        ));
    }
    c
}

fn schedule_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let p = &state.prefs.tagger;
    let (h, m) = autotagger::parse_hhmm(&p.schedule_time).unwrap_or((3, 0));
    let mut c = card(theme).key("tagger-schedule").child(
        text("Nightly pass")
            .font(TYPE_SUBHEAD)
            .color(theme.text_primary),
    );
    c = c.child(setting_row(
        "Tag new items every day",
        "Starts a pass of all new images at this time. It only runs while Suzaku is open; a pass missed at that time starts when you next open the app. Off by default.",
        toggle_switch("tagger-schedule-on", "Nightly pass", p.schedule_enabled, theme, |s| {
            s.prefs.tagger.schedule_enabled = !s.prefs.tagger.schedule_enabled;
            s.save_prefs();
        }),
        theme,
    ));
    if p.schedule_enabled {
        let set_time = |s: &mut DesktopState, h: i32, m: i32| {
            let total = (h * 60 + m).rem_euclid(24 * 60);
            s.prefs.tagger.schedule_time = format!("{:02}:{:02}", total / 60, total % 60);
            s.save_prefs();
        };
        c = c.child(setting_row(
            "Time",
            "Local time.",
            row()
                .gap(12.0)
                .child(stepper(
                    "tagger-sched-h".into(),
                    format!("{h:02} h"),
                    theme,
                    move |s| set_time(s, h as i32 - 1, m as i32),
                    move |s| set_time(s, h as i32 + 1, m as i32),
                ))
                .child(stepper(
                    "tagger-sched-m".into(),
                    format!("{m:02} min"),
                    theme,
                    move |s| set_time(s, h as i32, m as i32 - 15),
                    move |s| set_time(s, h as i32, m as i32 + 15),
                )),
            theme,
        ));
        c = c.child(setting_row(
            "Also tag videos",
            "After the images, when they finished without an error.",
            toggle_switch(
                "tagger-schedule-videos",
                "Also tag videos",
                p.schedule_videos,
                theme,
                |s| {
                    s.prefs.tagger.schedule_videos = !s.prefs.tagger.schedule_videos;
                    s.save_prefs();
                },
            ),
            theme,
        ));
    }
    c
}

// ── Tuning tabs ──────────────────────────────────────────────────────────────────────────────

fn save_bar(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let panel = &state.tagger_panel;
    let dirty = panel.dirty();
    let install = state.tagger_install();
    let dir = install.data().join("config");
    row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(pill(
            "tagger-save",
            "Save",
            Some(&assets::CHECK),
            true,
            dirty,
            theme,
            |s: &mut DesktopState| {
                let wake = s.waker.clone();
                s.tagger_panel.begin_save(wake);
            },
        ))
        .child(pill(
            "tagger-revert",
            "Revert",
            Some(&assets::UNDO),
            false,
            dirty,
            theme,
            |s: &mut DesktopState| {
                if let Some(l) = &s.tagger_panel.loaded {
                    s.tagger_panel.cfg = l.cfg.clone();
                }
                s.tagger_panel.notice = None;
            },
        ))
        .child(pill(
            "tagger-reset-all",
            "Reset to defaults",
            None,
            false,
            !panel.cfg.is_default(),
            theme,
            |s: &mut DesktopState| s.tagger_panel.cfg = tagger_config::TaggerConfig::default(),
        ))
        .child(el().grow(1.0))
        .child(
            text(if dirty { "Unsaved changes" } else { "Saved" })
                .font(TYPE_META)
                .color(if dirty {
                    warning(theme)
                } else {
                    theme.text_tertiary
                }),
        )
        .child(
            small_button(
                "tagger-config-folder",
                "Open config folder",
                &assets::FOLDER_OPEN,
                theme,
            )
            .on_press_tx(move |_s: &mut DesktopState, tx: &mut Tx| {
                let _ = std::fs::create_dir_all(&dir);
                let _ = tx.reveal_path(&dir);
            }),
        )
}

fn tuning_unavailable(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    let panel = &state.tagger_panel;
    let Some(l) = &panel.loaded else {
        return Some(col().child(hint(
            if panel.loading {
                "Reading the tagger's settings…"
            } else {
                "Open the Run tab first so the tagger's install is found."
            },
            theme,
        )));
    };
    l.config_error.as_ref().map(|e| {
        col().gap(8.0).child(note(e, failure(theme))).child(hint(
            "The settings file was left exactly as it is. Fix or remove it, then reload.",
            theme,
        ))
    })
}

fn thresholds_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    if let Some(e) = tuning_unavailable(state, theme) {
        return e;
    }
    let panel = &state.tagger_panel;
    let loaded = panel.loaded.as_ref().expect("checked");
    let Some(info) = &loaded.info else {
        return col().gap(8.0).child(note(loaded.info_error.as_deref().unwrap_or("The tagger's defaults are not available."), warning(theme))).child(hint("The Labels and Folder rules tabs still work; their changes are saved and take effect once the tagger update is installed.", theme));
    };
    let cfg = &panel.cfg;
    let mut tab = col().w_full().gap(12.0);
    let mut groups = card(theme).key("tagger-groups").child(text("Tag groups").font(TYPE_SUBHEAD).color(theme.text_primary)).child(hint("A tag is written when its WD score reaches its group's threshold (photos need the bonus on top). Turning a group off stops writing its tags; scores are still computed.", theme));
    for g in &info.groups {
        let enabled = cfg.group_enabled(g);
        let default = info.defaults.thresholds.get(g).copied();
        let gname = g.clone();
        let mut r = row().w_full().gap(12.0).center_y().child(
            text(g.clone())
                .font(TYPE_BODY_MEDIUM)
                .color(if enabled {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                })
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
        if let Some(def) = default {
            let value = cfg.thresholds.get(g).copied().unwrap_or(def);
            let (g1, g2, g3) = (g.clone(), g.clone(), g.clone());
            let changed = cfg.thresholds.contains_key(g);
            r = r
                .child(
                    text(format!("default {def:.3}"))
                        .font(TYPE_META_TABULAR)
                        .color(theme.text_tertiary),
                )
                .child(stepper(
                    format!("tagger-th-{g}"),
                    format!("{value:.3}"),
                    theme,
                    move |s| step_threshold(s, &g1, -0.005),
                    move |s| step_threshold(s, &g2, 0.005),
                ));
            r = r.child(pill(
                format!("tagger-th-reset-{g}"),
                "Reset",
                None,
                false,
                changed,
                theme,
                move |s: &mut DesktopState| {
                    s.tagger_panel.cfg.thresholds.remove(&g3);
                },
            ));
        }
        r = r.child(toggle_switch(
            format!("tagger-group-{g}"),
            format!("Write {g} tags"),
            enabled,
            theme,
            move |s| {
                let on = s.tagger_panel.cfg.group_enabled(&gname);
                s.tagger_panel.cfg.set_group_enabled(&gname, !on);
            },
        ));
        groups = groups.child(r);
    }
    tab = tab.child(groups);

    let photo = cfg.photo_bonus.unwrap_or(info.defaults.photo_bonus);
    let wd = cfg
        .character_threshold
        .wd
        .or(info.defaults.character_threshold.get("wd").copied())
        .unwrap_or(0.85);
    let px = cfg
        .character_threshold
        .pixai
        .or(info.defaults.character_threshold.get("pixai").copied())
        .unwrap_or(0.85);
    let (def_photo, def_wd, def_px) = (
        info.defaults.photo_bonus,
        info.defaults
            .character_threshold
            .get("wd")
            .copied()
            .unwrap_or(0.85),
        info.defaults
            .character_threshold
            .get("pixai")
            .copied()
            .unwrap_or(0.85),
    );
    tab = tab.child(
        card(theme)
            .key("tagger-models-th")
            .child(text("Per model").font(TYPE_SUBHEAD).color(theme.text_primary))
            .child(setting_row("Photo bonus (WD)", &format!("Added to every group threshold when the image looks like a photo. Default {def_photo:.3}."), stepper("tagger-photo".into(), format!("{photo:.3}"), theme, move |s| step_photo(s, -0.005, def_photo), move |s| step_photo(s, 0.005, def_photo)), theme))
            .child(setting_row("Character threshold, WD", &format!("A WD character tag is written at this score. Default {def_wd:.2}."), stepper("tagger-char-wd".into(), format!("{wd:.3}"), theme, move |s| step_char(s, true, -0.01, def_wd), move |s| step_char(s, true, 0.01, def_wd)), theme))
            .child(setting_row("Character threshold, PixAI", &format!("Same for PixAI. Default {def_px:.2}."), stepper("tagger-char-pixai".into(), format!("{px:.3}"), theme, move |s| step_char(s, false, -0.01, def_px), move |s| step_char(s, false, 0.01, def_px)), theme))
            .child(hint("SigLIP2 (medium and setting tags) uses a threshold calibrated for each label; those are not edited here.", theme)),
    );

    let mut mal = card(theme)
        .key("tagger-malform-th")
        .child(
            text("Malformation checks")
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary),
        )
        .child(hint(
            "Each check suggests its tag at this probability. A value above 1 turns the check off.",
            theme,
        ));
    for (head, def) in &info.malform {
        let value = cfg.malform.get(head).copied().unwrap_or(def.default);
        let off = value > 1.0;
        let (h1, h2, h3) = (head.clone(), head.clone(), head.clone());
        let default = def.default;
        mal = mal.child(
            row()
                .w_full()
                .gap(12.0)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(
                            text(def.tag.clone())
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary),
                        )
                        .child(
                            text(format!(
                                "check “{head}”, default {}",
                                if default > 1.0 {
                                    "off".to_string()
                                } else {
                                    format!("{default:.2}")
                                }
                            ))
                            .font(TYPE_META)
                            .color(theme.text_tertiary),
                        ),
                )
                .child(if off {
                    chip("Off", warning(theme), theme)
                } else {
                    chip("On", success(theme), theme)
                })
                .child(stepper(
                    format!("tagger-mal-{head}"),
                    format!("{value:.2}"),
                    theme,
                    move |s| step_malform(s, &h1, -0.01, default),
                    move |s| step_malform(s, &h2, 0.01, default),
                ))
                .child(pill(
                    format!("tagger-mal-reset-{head}"),
                    "Reset",
                    None,
                    false,
                    cfg.malform.contains_key(head),
                    theme,
                    move |s: &mut DesktopState| {
                        s.tagger_panel.cfg.malform.remove(&h3);
                    },
                )),
        );
    }
    tab.child(mal).child(save_bar(state, theme))
}

fn step_threshold(s: &mut DesktopState, group: &str, delta: f64) {
    let Some(info) = s.tagger_panel.loaded.as_ref().and_then(|l| l.info.as_ref()) else {
        return;
    };
    let default = info.defaults.thresholds.get(group).copied();
    let now = s
        .tagger_panel
        .cfg
        .thresholds
        .get(group)
        .copied()
        .or(default)
        .unwrap_or(0.5);
    s.tagger_panel
        .cfg
        .set_threshold(group, (now + delta).clamp(0.0, 1.0), default);
}

fn step_photo(s: &mut DesktopState, delta: f64, default: f64) {
    let now = s.tagger_panel.cfg.photo_bonus.unwrap_or(default);
    let v = tagger_config::round3((now + delta).clamp(0.0, 0.5));
    s.tagger_panel.cfg.photo_bonus = ((v - default).abs() > 1e-9).then_some(v);
}

fn step_char(s: &mut DesktopState, wd: bool, delta: f64, default: f64) {
    let c = &mut s.tagger_panel.cfg.character_threshold;
    let slot = if wd { &mut c.wd } else { &mut c.pixai };
    let v = tagger_config::round3((slot.unwrap_or(default) + delta).clamp(0.0, 1.0));
    *slot = ((v - default).abs() > 1e-9).then_some(v);
}

fn step_malform(s: &mut DesktopState, head: &str, delta: f64, default: f64) {
    let now = s
        .tagger_panel
        .cfg
        .malform
        .get(head)
        .copied()
        .unwrap_or(default);
    s.tagger_panel
        .cfg
        .set_malform(head, (now + delta).clamp(0.0, 2.0), Some(default));
}

fn labels_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let panel = &state.tagger_panel;
    let Some(l) = &panel.loaded else {
        return col().child(hint(
            if panel.loading {
                "Reading the tagger's settings…"
            } else {
                "Open the Run tab first so the tagger's install is found."
            },
            theme,
        ));
    };
    if let Some(e) = &l.label_error {
        return col().child(note(e, failure(theme)));
    }
    if let Some(e) = &l.config_error {
        return col().gap(8.0).child(note(e, failure(theme)));
    }
    let needle = panel.label_search.text.trim().to_lowercase();
    let editable = tagger_config::editable_labels(&l.labels);
    let filtered: Vec<&&tagger_config::Label> = editable
        .iter()
        .filter(|lab| {
            needle.is_empty()
                || lab.raw.to_lowercase().contains(&needle.replace(' ', "_"))
                || lab.pretty().to_lowercase().contains(&needle)
        })
        .filter(|lab| {
            let cur = panel
                .cfg
                .label_policy
                .get(&lab.raw)
                .copied()
                .or(lab.shipped());
            match panel.label_filter {
                LabelFilter::All => true,
                LabelFilter::Emit => cur == Some(Policy::Emit),
                LabelFilter::Admit => cur == Some(Policy::Admit),
                LabelFilter::Drop => cur == Some(Policy::Drop),
                LabelFilter::Changed => panel.cfg.label_policy.contains_key(&lab.raw),
            }
        })
        .collect();
    let pages = filtered.len().div_ceil(PAGE_ROWS).max(1);
    let page = panel.label_page.min(pages - 1);
    let mut tab = col().w_full().gap(12.0);
    let mut c = card(theme).key("tagger-labels").child(text("Label policy").font(TYPE_SUBHEAD).color(theme.text_primary)).child(hint("Per WD label: Drop never writes it. Emit and Admit are both written (they record whether the label came from the original tag set or was admitted later). Rows with a coloured mark differ from the tagger's shipped list.", theme));
    c = c.child(
        row()
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(field(
                &panel.label_search,
                "tagger-label-search",
                "Search labels",
                "Search labels",
                theme,
                |s| &mut s.tagger_panel.label_search,
            ))
            .child(segmented_control(
                "tagger-label-filter",
                panel.label_filter,
                &[
                    ("All", LabelFilter::All),
                    ("Emit", LabelFilter::Emit),
                    ("Admit", LabelFilter::Admit),
                    ("Drop", LabelFilter::Drop),
                    ("Changed", LabelFilter::Changed),
                ],
                theme,
                |s, f| {
                    s.tagger_panel.label_filter = f;
                    s.tagger_panel.label_page = 0;
                },
            )),
    );
    for lab in filtered.iter().skip(page * PAGE_ROWS).take(PAGE_ROWS) {
        let shipped = lab.shipped().unwrap_or(Policy::Emit);
        let current = panel
            .cfg
            .label_policy
            .get(&lab.raw)
            .copied()
            .unwrap_or(shipped);
        let changed = current != shipped;
        let mut seg = row()
            .gap(2.0)
            .padding(2.0)
            .radius(ui::RADIUS_CONTROL)
            .fill(theme.sidebar)
            .border(1.0, theme.border);
        for p in Policy::ALL {
            let on = p == current;
            let raw = lab.raw.clone();
            seg = seg.child(
                el().key(format!("tagger-pol-{}-{}", lab.raw, p.label()))
                    .h(22.0)
                    .px(9.0)
                    .radius(ui::RADIUS_SMALL)
                    .center()
                    .role("button")
                    .label(format!("{} {}", p.label(), lab.pretty()))
                    .checked(on)
                    .focusable(true)
                    .fill(if on {
                        if p == Policy::Drop {
                            with_alpha(failure(theme), 0.28)
                        } else {
                            theme.selrow
                        }
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover_fill(if on { theme.selrow } else { theme.hover })
                    .on_press(move |s: &mut DesktopState| {
                        s.tagger_panel.cfg.set_policy(&raw, p, shipped)
                    })
                    .child(text(p.label()).font(TYPE_META_MEDIUM).color(if on {
                        theme.text_primary
                    } else {
                        theme.text_secondary
                    })),
            );
        }
        c = c.child(
            row()
                .key(format!("tagger-label-{}", lab.raw))
                .w_full()
                .gap(10.0)
                .center_y()
                .child(el().size(6.0, 6.0).radius(3.0).fill(if changed {
                    warning(theme)
                } else {
                    Color::TRANSPARENT
                }))
                .child(
                    text(lab.pretty())
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    text(format!("{} in library", lab.library_count))
                        .font(TYPE_META_TABULAR)
                        .color(theme.text_tertiary),
                )
                .child(seg),
        );
    }
    if filtered.is_empty() {
        c = c.child(hint("No label matches.", theme));
    }
    c = c.child(
        row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(
                text(format!(
                    "{} labels · page {} of {} · {} changed",
                    filtered.len(),
                    page + 1,
                    pages,
                    panel.cfg.label_policy.len()
                ))
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .grow(1.0),
            )
            .child(pill(
                "tagger-label-prev",
                "Previous",
                Some(&assets::CARET_LEFT),
                false,
                page > 0,
                theme,
                move |s: &mut DesktopState| s.tagger_panel.label_page = page.saturating_sub(1),
            ))
            .child(pill(
                "tagger-label-next",
                "Next",
                Some(&assets::CARET_RIGHT),
                false,
                page + 1 < pages,
                theme,
                move |s: &mut DesktopState| s.tagger_panel.label_page = page + 1,
            )),
    );
    tab = tab.child(c);
    tab.child(save_bar(state, theme))
}

fn folders_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    if let Some(e) = tuning_unavailable(state, theme) {
        return e;
    }
    let panel = &state.tagger_panel;
    let loaded = panel.loaded.as_ref().expect("checked");
    let cfg = &panel.cfg;
    let mut tab = col().w_full().gap(12.0);
    let mut add = card(theme).key("tagger-folder-add").child(text("Folder rules").font(TYPE_SUBHEAD).color(theme.text_primary)).child(hint("A folder whose name matches a rule gets that Character tag (and its series). A name is matched in lower case without punctuation noise; “Hu Tao (Genshin)” is the key “hu tao”.", theme));
    let key = panel.folder_key_edit.text.clone();
    let character = panel.folder_char_edit.text.clone();
    let normal = tagger_config::normalize_folder_key(&key);
    let can_add = !normal.is_empty() && !character.trim().is_empty();
    add = add.child(
        row()
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(field(
                &panel.folder_key_edit,
                "tagger-folder-key",
                "Folder name",
                "Folder name",
                theme,
                |s| &mut s.tagger_panel.folder_key_edit,
            ))
            .child(icon(&assets::CARET_RIGHT, 12.0).color(theme.text_tertiary))
            .child(field(
                &panel.folder_char_edit,
                "tagger-folder-char",
                "Character tag",
                "Character tag",
                theme,
                |s| &mut s.tagger_panel.folder_char_edit,
            ))
            .child(pill(
                "tagger-folder-add-go",
                "Add",
                Some(&assets::PLUS),
                true,
                can_add,
                theme,
                move |s: &mut DesktopState| {
                    let rule = tagger_config::FolderRule {
                        key: normal.clone(),
                        character: character.trim().to_string(),
                    };
                    let rules = &mut s.tagger_panel.cfg.folder_rules.added;
                    if !rules.contains(&rule) {
                        rules.push(rule);
                    }
                    s.tagger_panel.folder_key_edit = TextEdit::new("");
                    s.tagger_panel.folder_char_edit = TextEdit::new("");
                },
            )),
    );
    if !cfg.folder_rules.added.is_empty() {
        add = add.child(section_label("YOUR RULES", theme));
    }
    for (i, r) in cfg.folder_rules.added.iter().enumerate() {
        add = add.child(
            row()
                .key(format!("tagger-added-{i}"))
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    text(r.key.clone())
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .w(220.0)
                        .truncate(),
                )
                .child(icon(&assets::CARET_RIGHT, 11.0).color(theme.text_tertiary))
                .child(
                    text(r.character.clone())
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(pill(
                    format!("tagger-added-remove-{i}"),
                    "Remove",
                    Some(&assets::X_MARK),
                    false,
                    true,
                    theme,
                    move |s: &mut DesktopState| {
                        let rules = &mut s.tagger_panel.cfg.folder_rules.added;
                        if i < rules.len() {
                            rules.remove(i);
                        }
                    },
                )),
        );
    }
    tab = tab.child(add);

    let needle = panel.folder_search.text.trim().to_lowercase();
    let shipped = &loaded.folder_rules;
    let matches: Vec<&(String, String, f64, u64)> = shipped
        .iter()
        .filter(|(k, c, _, _)| {
            needle.is_empty() || k.contains(&needle) || c.to_lowercase().contains(&needle)
        })
        .collect();
    let mut list = card(theme)
        .key("tagger-folder-shipped")
        .child(
            text(format!("Shipped rules ({})", shipped.len()))
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary),
        )
        .child(field(
            &panel.folder_search,
            "tagger-folder-search",
            "Search shipped rules",
            "Search shipped rules",
            theme,
            |s| &mut s.tagger_panel.folder_search,
        ));
    for (k, c, precision, support) in matches.iter().take(PAGE_ROWS) {
        let disabled = cfg.folder_rules.disabled_keys.contains(k);
        let key = k.clone();
        list = list.child(
            row()
                .key(format!("tagger-rule-{k}"))
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    text(k.clone())
                        .font(TYPE_BODY_MEDIUM)
                        .color(if disabled {
                            theme.text_tertiary
                        } else {
                            theme.text_primary
                        })
                        .w(200.0)
                        .truncate(),
                )
                .child(icon(&assets::CARET_RIGHT, 11.0).color(theme.text_tertiary))
                .child(
                    text(c.clone())
                        .font(TYPE_BODY_MEDIUM)
                        .color(if disabled {
                            theme.text_tertiary
                        } else {
                            theme.text_primary
                        })
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    text(format!("{:.0}% of {}", precision * 100.0, support))
                        .font(TYPE_META_TABULAR)
                        .color(theme.text_tertiary),
                )
                .child(toggle_switch(
                    format!("tagger-rule-on-{k}"),
                    format!("Use rule {k}"),
                    !disabled,
                    theme,
                    move |s| {
                        let list = &mut s.tagger_panel.cfg.folder_rules.disabled_keys;
                        if let Some(p) = list.iter().position(|x| *x == key) {
                            list.remove(p);
                        } else {
                            list.push(key.clone());
                            list.sort();
                        }
                    },
                )),
        );
    }
    if matches.len() > PAGE_ROWS {
        list = list.child(hint(
            &format!(
                "Showing {PAGE_ROWS} of {} matches; search to narrow them down.",
                matches.len()
            ),
            theme,
        ));
    }
    if matches.is_empty() {
        list = list.child(hint("No shipped rule matches.", theme));
    }
    tab.child(list).child(save_bar(state, theme))
}

// ── Models ───────────────────────────────────────────────────────────────────────────────────

fn models_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let panel = &state.tagger_panel;
    let install = state.tagger_install();
    let mut tab = col().w_full().gap(12.0);
    let mut c = card(theme)
        .key("tagger-models")
        .child(text("Models").font(TYPE_SUBHEAD).color(theme.text_primary))
        .child(hint(
            &format!(
                "Models live in {} (HF_HUB_OFFLINE=1: the tagger never downloads by itself).",
                install.home().display()
            ),
            theme,
        ));
    for def in autotagger::MODELS.iter() {
        let status = panel.probe.as_ref().and_then(|p| {
            p.models
                .iter()
                .find(|(id, _)| *id == def.id)
                .map(|(_, s)| s.clone())
        });
        let handle = panel.download_for(def.id);
        let dl = handle.map(|d| d.progress());
        let verifying = handle.is_some_and(|d| d.is_verifying());
        let confirming_discard = panel.pending_discard_download == Some(def.id);
        let disk_partial = panel.partial_bytes_for(def.id);
        let (label, color) = match &status {
            Some(ModelStatus::Installed { size, version }) => (
                format!(
                    "Installed · {} · {version}",
                    model_download::format_bytes(*size)
                ),
                success(theme),
            ),
            Some(ModelStatus::Missing) => (
                if def.optional {
                    "Not installed (optional)".to_string()
                } else {
                    "Missing".to_string()
                },
                if def.optional {
                    theme.text_tertiary
                } else {
                    failure(theme)
                },
            ),
            None => ("Checking…".to_string(), theme.text_tertiary),
        };
        let mut left = col()
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text(def.name)
                    .font(TYPE_BODY_MEDIUM)
                    .color(theme.text_primary),
            )
            .child(
                text(format!("{} · about {}", def.role, def.approx))
                    .font(TYPE_META)
                    .color(theme.text_tertiary),
            )
            .child(text(label).font(TYPE_META).color(color));
        let mut r = row().w_full().gap(12.0).center_y();
        match (def.source, &dl) {
            (_, Some(p)) if p.active() => {
                left = left.child(progress_bar(p.fraction(), theme.accent, theme));
                let mut line = format!(
                    "{} of {}",
                    model_download::format_bytes(p.bytes_done),
                    model_download::format_bytes(p.bytes_total)
                );
                if p.rate > 1.0 {
                    line.push_str(&format!(
                        " · {}/s",
                        model_download::format_bytes(p.rate as u64)
                    ));
                }
                if let Some(eta) = p.eta_secs() {
                    line.push_str(&format!(
                        " · about {} left",
                        plugin_jobs::format_duration(eta)
                    ));
                }
                if !p.file.is_empty() {
                    line.push_str(&format!(" · {}", p.file));
                }
                left = left.child(
                    text(if p.phase == Phase::Resolving {
                        "Asking Hugging Face…".to_string()
                    } else if verifying {
                        "Verifying download…".to_string()
                    } else {
                        line
                    })
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_secondary)
                    .w_full()
                    .truncate(),
                );
                let id = def.id;
                let mut actions = row().gap(ui::GAP_INLINE).center_y().child(pill(
                    format!("tagger-dl-pause-{id}"),
                    "Pause",
                    Some(&assets::PAUSE_FILLED),
                    false,
                    true,
                    theme,
                    move |s: &mut DesktopState| {
                        s.tagger_panel.pause_download(id);
                    },
                ));
                let i_discard = install.clone();
                if confirming_discard {
                    actions = actions
                        .child(pill(
                            format!("tagger-dl-discard-confirm-{id}"),
                            "Discard partial",
                            Some(&assets::TRASH),
                            false,
                            true,
                            theme,
                            move |s: &mut DesktopState| {
                                let wake = s.waker.clone();
                                s.tagger_panel.discard_download(&i_discard, id, wake);
                            },
                        ))
                        .child(pill(
                            format!("tagger-dl-discard-keep-{id}"),
                            "Keep",
                            Some(&assets::X_MARK),
                            false,
                            true,
                            theme,
                            |s: &mut DesktopState| s.tagger_panel.cancel_discard_download(),
                        ));
                } else {
                    actions = actions.child(pill(
                        format!("tagger-dl-cancel-{id}"),
                        "Discard…",
                        Some(&assets::X_MARK),
                        false,
                        true,
                        theme,
                        move |s: &mut DesktopState| {
                            s.tagger_panel.request_discard_download(id);
                        },
                    ));
                }
                r = r.child(left).child(actions);
            }
            (Source::Hf { gated, .. }, _) => {
                let missing = !matches!(status, Some(ModelStatus::Installed { .. }));
                let paused = dl.as_ref().is_some_and(|p| p.phase == Phase::Paused);
                let failed = dl.as_ref().and_then(|p| p.error.as_ref());
                let saved_bytes = dl
                    .as_ref()
                    .filter(|p| p.phase == Phase::Paused)
                    .map(|p| p.bytes_done)
                    .unwrap_or(0)
                    .max(disk_partial);
                if paused {
                    if let Some(p) = &dl {
                        left = left.child(progress_bar(p.fraction(), theme.accent, theme));
                    }
                    left = left.child(hint(
                        &format!("Paused at {}", model_download::format_bytes(saved_bytes)),
                        theme,
                    ));
                } else if let Some(e) = failed {
                    left = left.child(note(e, failure(theme)));
                } else if saved_bytes > 0 {
                    left = left.child(hint(
                        &format!(
                            "Partial download ({}) ready to resume",
                            model_download::format_bytes(saved_bytes)
                        ),
                        theme,
                    ));
                }
                if gated {
                    left = left.child(hint("Gated on Hugging Face: accept its terms there, then set HF_TOKEN or paste a token below (kept only until the app closes).", theme));
                }
                let id = def.id;
                let i2 = install.clone();
                let installed = !missing;
                let has_partial = paused || saved_bytes > 0;
                let primary_label = if failed.is_some() {
                    "Retry"
                } else if has_partial {
                    "Resume"
                } else if installed {
                    "Update"
                } else {
                    "Download"
                };
                let primary_icon = if has_partial {
                    &assets::PLAY_FILLED
                } else if failed.is_some() {
                    &assets::REFRESH
                } else {
                    &assets::FOLDER_DOWNLOAD
                };
                let mut actions = row().gap(ui::GAP_INLINE).center_y().child(pill(
                    format!("tagger-dl-{id}"),
                    primary_label,
                    Some(primary_icon),
                    missing || has_partial || failed.is_some(),
                    true,
                    theme,
                    move |s: &mut DesktopState| {
                        let wake = s.waker.clone();
                        if let Err(e) = s.tagger_panel.start_download(&i2, id, wake) {
                            s.tagger_panel.notice = Some((false, e));
                        }
                    },
                ));
                if has_partial {
                    let i_discard = install.clone();
                    if confirming_discard {
                        actions = actions
                            .child(pill(
                                format!("tagger-dl-discard-confirm-{id}"),
                                "Discard partial",
                                Some(&assets::TRASH),
                                false,
                                true,
                                theme,
                                move |s: &mut DesktopState| {
                                    let wake = s.waker.clone();
                                    s.tagger_panel.discard_download(&i_discard, id, wake);
                                },
                            ))
                            .child(pill(
                                format!("tagger-dl-discard-keep-{id}"),
                                "Keep",
                                Some(&assets::X_MARK),
                                false,
                                true,
                                theme,
                                |s: &mut DesktopState| s.tagger_panel.cancel_discard_download(),
                            ));
                    } else {
                        actions = actions.child(pill(
                            format!("tagger-dl-cancel-{id}"),
                            "Discard…",
                            Some(&assets::X_MARK),
                            false,
                            true,
                            theme,
                            move |s: &mut DesktopState| {
                                s.tagger_panel.request_discard_download(id);
                            },
                        ));
                    }
                }
                r = r.child(left).child(actions);
            }
            (Source::Manual { how, .. }, _) => {
                left = left.child(hint(how, theme));
                r = r.child(left);
            }
        }
        c = c.child(r);
    }
    c = c.child(
        row()
            .w_full()
            .gap(ui::GAP_ROW)
            .center_y()
            .child(
                text("Hugging Face token")
                    .font(TYPE_META)
                    .color(theme.text_secondary),
            )
            .child(field(
                &panel.token_edit,
                "tagger-token-input",
                "Hugging Face token (kept in memory only)",
                "hf_… (optional, for gated models)",
                theme,
                |s| &mut s.tagger_panel.token_edit,
            )),
    );
    tab = tab.child(c);
    tab.child(hint("Downloads resume after an interruption and each file is verified for integrity against Hugging Face before it is used.", theme))
}

// ── Snapshot scenes (`--snap --scene tagger-run`, …) ─────────────────────────────────────────

const DEMO_INFO: &str = r#"{"version":1,"config_path":"D:\\Suzaku\\autotag\\data\\config\\tagger.json","groups":["Medium","Rating","Character","Series","Performer","Count","Anatomy","Setting","Clothing","Other","Hair & Eyes","Pose & Framing","Act","Expression","Person","Objects","Style","Traits","AI Artifacts"],"content_groups":["Count","Clothing","Anatomy","Other","Hair & Eyes","Objects","Act","Pose & Framing","Setting","Expression","Traits","Style","AI Artifacts"],"defaults":{"thresholds":{"Count":0.52,"Clothing":0.405,"Anatomy":0.455,"Other":0.555,"Hair & Eyes":0.455,"Objects":0.5,"Act":0.5,"Pose & Framing":0.455,"Setting":0.455,"Expression":0.455,"Traits":0.505,"Style":0.48,"AI Artifacts":0.555},"photo_bonus":0.075,"character_threshold":{"wd":0.85,"pixai":0.85}},"malform":{"clone":{"tag":"ai: duplicated","default":0.95},"limbs":{"tag":"ai: extra limbs","default":1.01},"hands":{"tag":"ai: bad hands","default":1.01},"face":{"tag":"ai: bad face","default":1.01}},"malform_off":1.01}"#;

const DEMO_LABELS: &str = "raw_name\tcategory\tstatus\tlibrary_count\tfires_in_sample\nlong_hair\tgeneral\tEMIT\t412803\t90\nsolo\tgeneral\tEMIT\t388120\t88\nlooking_at_viewer\tgeneral\tEMIT\t301552\t80\nbreasts\tgeneral\tEMIT\t290014\t71\nsmile\tgeneral\tEMIT\t210334\t52\nblush\tgeneral\tADMIT\t180221\t40\nsimple_background\tgeneral\tADMIT\t90113\t31\nthighhighs\tgeneral\tEMIT\t84231\t22\nbare_shoulders\tgeneral\tDROP\t0\t0\nrealistic\tgeneral\tADMIT\t61220\t18\nindoors\tgeneral\tEMIT\t55010\t14\nmonochrome\tgeneral\tEMIT\t40118\t9\nwatermark\tgeneral\tDROP\t0\t0\nsignature\tgeneral\tDROP\t0\t0\n";

fn demo_loaded(install: &Install) -> autotagger::Loaded {
    let labels = tagger_config::parse_labels(DEMO_LABELS);
    let mut cfg = tagger_config::TaggerConfig::default();
    cfg.thresholds.insert("Clothing".into(), 0.43);
    cfg.thresholds.insert("Style".into(), 0.52);
    cfg.set_group_enabled("Traits", false);
    cfg.set_policy("blush", Policy::Drop, Policy::Admit);
    cfg.malform.insert("hands".into(), 0.9);
    cfg.folder_rules.added.push(tagger_config::FolderRule {
        key: "hu tao".into(),
        character: "Hu Tao".into(),
    });
    cfg.folder_rules.disabled_keys.push("2b".into());
    let rules = vec![
        ("2b".to_string(), "2b".to_string(), 1.0, 1882),
        ("ganyu".to_string(), "ganyu".to_string(), 1.0, 1589),
        (
            "raiden shogun".to_string(),
            "raiden shogun".to_string(),
            0.97,
            904,
        ),
        ("makima".to_string(), "makima".to_string(), 0.99, 611),
        ("rem".to_string(), "rem".to_string(), 0.93, 480),
    ];
    autotagger::Loaded {
        install: install.clone(),
        info: tagger_config::TaggerInfo::parse(DEMO_INFO).ok(),
        info_error: None,
        labels: std::sync::Arc::new(labels),
        label_error: None,
        folder_rules: std::sync::Arc::new(rules),
        cfg,
        config_error: None,
    }
}

fn demo_probe(install: &Install) -> Probe {
    let mut history = autotagger::History::default();
    let now = now_ms();
    history.last.insert(
        "image".into(),
        autotagger::RunWindow {
            start_ms: now - 3 * 3_600_000,
            end_ms: Some(now - 3_600_000),
            scope: "Tag images: all new items".into(),
            ..Default::default()
        },
    );
    Probe {
        install: install.clone(),
        status: InstallStatus::Ready,
        runner_interface: true,
        selection_images: true,
        selection_videos: true,
        image_pass: PassState::InProgress(vec!["list".into(), "thumbs".into()]),
        video_pass: PassState::Complete,
        models: vec![
            (
                "wd",
                ModelStatus::Installed {
                    size: 1_260_800_000,
                    version: "b25b82a".into(),
                },
            ),
            (
                "siglip",
                ModelStatus::Installed {
                    size: 4_585_000_000,
                    version: "7f2c9e1".into(),
                },
            ),
            ("pixai", ModelStatus::Missing),
            (
                "malform",
                ModelStatus::Installed {
                    size: 860_000_000,
                    version: "2026-12-12".into(),
                },
            ),
            (
                "insightface",
                ModelStatus::Installed {
                    size: 630_000_000,
                    version: "2026-12-12".into(),
                },
            ),
            ("qwen", ModelStatus::Missing),
        ],
        partials: Vec::new(),
        history,
    }
}

fn demo_job(running: bool) {
    let now = now_ms();
    let mut spec = JobSpec::new(
        autotagger::PLUGIN_ID,
        "image",
        "Tag images: all new items",
        "python",
        vec![],
    );
    spec.resume_args = Some(vec![]);
    spec.stages = autotagger::IMAGE_STAGES
        .iter()
        .map(|s| s.to_string())
        .collect();
    let record = plugin_jobs::JobRecord {
        spec,
        state: if running {
            JobState::Running
        } else {
            JobState::Paused
        },
        started_ms: now - 47 * 60_000,
        ended_ms: (!running).then_some(now),
        progress: plugin_jobs::Progress {
            stage: "score".into(),
            stage_index: 3,
            stage_count: 5,
            part: "wd".into(),
            done: 41_280,
            total: 120_000,
            rate: 52.7,
            eta_secs: Some(1491),
            message: String::new(),
        },
        exit_code: None,
        error: None,
        runs: 1,
    };
    let log = [
        "2026-12-14 04:02:11 stage list",
        "2026-12-14 04:03:52 listed 120000 eligible untagged images (written 1058450, nothumb 312, excluded 0)",
        "2026-12-14 04:03:52 stage thumbs",
        "2026-12-14 04:19:30 thumbnails cached: 119994 ok, 6 no-thumb",
        "2026-12-14 04:19:30 stage score",
        "2026-12-14 04:21:02   [score] wd: 120000 to score (0 cached)",
        "2026-12-14 04:49:07   [score]   wd 41280/120000  52.7/s",
    ];
    plugin_jobs::global().insert_demo(record, log.iter().map(|l| l.to_string()).collect());
}

fn scene_base(dark: bool) -> DesktopState {
    let mut state = crate::demo_state(dark, crate::state::ActiveView::SetDetail);
    state.prefs.tagger = Default::default();
    state
}

fn tagger_scene(dark: bool, tab: Tab) -> DesktopState {
    let mut state = scene_base(dark);
    plugins::install_scene_plugins(&mut state, &[autotagger::PLUGIN_ID]);
    let install = state.tagger_install();
    demo_job(true);
    state.runner_panel = Some(autotagger::PLUGIN_ID.to_string());
    let panel = &mut state.tagger_panel;
    panel.open = true;
    panel.tab = tab;
    panel.install_edit = TextEdit::new(install.root.to_string_lossy().as_ref());
    panel.probe = Some(demo_probe(&install));
    let loaded = demo_loaded(&install);
    panel.cfg = loaded.cfg.clone();
    panel.loaded = Some(loaded);
    panel.cfg.thresholds.insert("Count".into(), 0.55);
    panel.scope = ScopeKind::Folder;
    panel.scope_edit = TextEdit::new("Kyoto 2025");
    if tab == Tab::Models {
        panel.downloads.push((
            "pixai",
            model_download::Download::demo(model_download::Progress::demo(
                "model_v0.9.pth",
                512_000_000,
                1_271_546_227,
                18_400_000.0,
            )),
        ));
    }
    state.runner_log_open = tab == Tab::Run && !dark;
    state
}

pub fn scene_popover(dark: bool) -> DesktopState {
    let mut state = scene_base(dark);
    plugins::install_scene_plugins(
        &mut state,
        &[
            autotagger::PLUGIN_ID,
            crate::funscript::PLUGIN_ID,
            crate::prompt_tags::PLUGIN_ID,
        ],
    );
    demo_job(true);
    state.runner_popover_open = true;
    state
}

pub fn scene_tagger(dark: bool, tab: Tab) -> DesktopState {
    tagger_scene(dark, tab)
}

pub fn scene_selection(dark: bool) -> DesktopState {
    let mut state = scene_base(dark);
    plugins::install_scene_plugins(&mut state, &[autotagger::PLUGIN_ID]);
    let install = state.tagger_install();
    state.runner_panel = Some(autotagger::PLUGIN_ID.into());
    state.multi_selection = (1..=12).map(phoenix_core::ItemId).collect();
    let mut probe = demo_probe(&install);
    probe.image_pass = PassState::Complete;
    let panel = &mut state.tagger_panel;
    panel.open = true;
    panel.scope = ScopeKind::Selection;
    panel.install_edit = TextEdit::new(install.root.to_string_lossy().as_ref());
    panel.probe = Some(probe);
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_jobs_wake_at_the_next_visible_time_change() {
        let ms = std::time::Duration::from_millis;
        assert_eq!(clock_tick(1234, 1200), (0, ms(1000)));
        assert_eq!(clock_tick(1234, 2233), (0, ms(1)));
        assert_eq!(clock_tick(1234, 2234), (1, ms(1000)));
        assert_eq!(clock_tick(0, 3_599_999), (3599, ms(1)));
        assert_eq!(clock_tick(0, 3_600_000), (3600, ms(60_000)));
        assert_eq!(clock_tick(0, 3_661_000), (3660, ms(59_000)));
    }

    #[test]
    fn only_a_blank_limit_means_all_eligible_items() {
        assert_eq!(item_limit("  "), Some(0));
        assert_eq!(item_limit(" 125 "), Some(125));
        for raw in ["0", "-1", "0.5", "word", "4294967296"] {
            assert_eq!(item_limit(raw), None);
        }
    }

    #[test]
    fn selection_click_uses_current_membership_and_refuses_an_empty_library() {
        let mut state = scene_selection(true);
        let _clear =
            plugins::TestPluginsGuard::install_and_enable(&mut state, &[autotagger::PLUGIN_ID]);
        let snapshot = state.unordered_selection();
        assert_eq!(snapshot.len(), 12);
        state.multi_selection.clear();
        state.selected_item = Some(phoenix_core::ItemId(55));
        assert_eq!(state.unordered_selection(), vec![phoenix_core::ItemId(55)]);
        assert!(!snapshot.contains(&phoenix_core::ItemId(55)));
        state.selected_item = None;
        state.start_pass(state.tagger_install(), PassKind::Image);
        assert!(
            state
                .tagger_panel
                .notice
                .as_ref()
                .is_some_and(|(_, msg)| msg.contains("Select files"))
        );
        assert!(!state.tagger_panel.starting());
    }

    #[test]
    fn a_read_only_library_cannot_start_a_pass() {
        let mut state = scene_selection(true);
        let _clear =
            plugins::TestPluginsGuard::install_and_enable(&mut state, &[autotagger::PLUGIN_ID]);
        state.prefs.read_only_mode = true;
        state.start_pass(state.tagger_install(), PassKind::Video);
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|s| s.contains("Read-only"))
        );
        assert!(!state.tagger_panel.starting());
    }

    #[test]
    fn the_badge_shows_running_jobs_before_runnable_plugins() {
        let _clear = plugins::TestPluginsGuard::clear();
        let mut s = DesktopState::default();
        // Zero bundled plugins out of the box -> badge count is 0.
        let (n, running) = badge(&s);
        assert_eq!(n, 0);
        assert!(!running);

        // Installing & enabling the Autotagger surfaces it as a runnable plugin.
        let _guard =
            plugins::TestPluginsGuard::install_and_enable(&mut s, &[autotagger::PLUGIN_ID]);
        let (n, running) = badge(&s);
        assert!(n >= 1, "an installed & enabled Autotagger is runnable");
        assert!(!running);
    }
}
