//! The Autotagger plugin: where the tagger is installed, how a run is started, its models, its schedule and the state of its panel.
//!
//! The tagger is a separate Python project (default `D:\Suzaku\autotag` on Windows: `src\` the code, `home\` the venv and models,
//! `data\` scores, ledgers and the config this app edits). Suzaku never imports it: a run is a **job** (`plugin_jobs.rs`) that starts
//! the tagger's own scripts with the tagger's environment (what `run.cmd` sets: `AUTOTAG_ROOT`, UTF-8 mode, `HF_HOME`,
//! `HF_HUB_OFFLINE`). The venv's python is started directly, not through `run.cmd`: `run.cmd` forwards at most nine arguments
//! through `%1`…`%9` and re-splits quoted ones (a rollback window `"2026-12-14 01:00"` would break), and every extra `cmd.exe` is
//! one more process to take down on cancel.
//!
//! Nothing here runs the tagger against a library by itself: every run is a button press (or the opt-in nightly schedule), and the
//! tests use a stub tagger in a temp folder.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Datelike, Local, NaiveDateTime, Timelike};
use rune::TextEdit;
use serde::{Deserialize, Serialize};

use crate::model_download::{self, Dest, Download};
use crate::plugin_jobs::{self, JobManager, JobRecord, JobSpec, JobState};
use crate::prefs_ext::TaggerPrefs;
use crate::tagger_config::{self, Label, TaggerConfig, TaggerInfo};

mod selection;

/// The official plugin this panel belongs to (`wd3-auto-tagger`, installed from `Fredddi43/suzaku-plugins`).
pub const PLUGIN_ID: &str = "wd3-auto-tagger";
pub const IMAGE_STAGES: [&str; 5] = ["list", "thumbs", "score", "write", "cleanup"];
pub const VIDEO_STAGES: [&str; 5] = ["list", "frames", "score", "write", "cleanup"];
const INFO_TIMEOUT: Duration = Duration::from_secs(60);

pub type Slot<T> = Arc<Mutex<Option<T>>>;

fn slot<T>() -> Slot<T> {
    Arc::new(Mutex::new(None))
}

fn take<T>(s: &Slot<T>) -> Option<T> {
    s.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn put<T>(s: &Slot<T>, v: T) {
    *s.lock().unwrap_or_else(|e| e.into_inner()) = Some(v);
}

// ── The install ──────────────────────────────────────────────────────────────────────────────

pub fn default_install_dir() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"D:\Suzaku\autotag")
    } else {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Suzaku").join("autotag"))
            .unwrap_or_else(|| PathBuf::from("Suzaku/autotag"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStatus {
    /// No tagger code at this folder.
    Missing,
    /// The code is there, the python environment is not (`setup_env.ps1` creates it).
    NeedsEnv,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub root: PathBuf,
}

impl Install {
    pub fn from_prefs(p: &TaggerPrefs) -> Self {
        let dir = p.install_dir.trim();
        Self {
            root: if dir.is_empty() {
                default_install_dir()
            } else {
                PathBuf::from(dir)
            },
        }
    }

    pub fn src(&self) -> PathBuf {
        self.root.join("src")
    }

    /// The folder with the python code (`src\eagle-autotag`).
    pub fn code(&self) -> PathBuf {
        self.src().join("eagle-autotag")
    }

    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    pub fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn hf_home(&self) -> PathBuf {
        self.home().join("hf")
    }

    pub fn venv_python(&self) -> PathBuf {
        if cfg!(windows) {
            self.home().join("venv").join("Scripts").join("python.exe")
        } else {
            self.home().join("venv").join("bin").join("python")
        }
    }

    pub fn status(&self) -> InstallStatus {
        if !self.code().join("image").join("local_pass.py").is_file() {
            InstallStatus::Missing
        } else if !self.venv_python().is_file() {
            InstallStatus::NeedsEnv
        } else {
            InstallStatus::Ready
        }
    }

    /// Whether this tagger build has the runner interface (scope, stop file, config overrides, `runner_info.py`).
    pub fn has_runner_interface(&self) -> bool {
        self.code().join("runner_iface.py").is_file()
            && self.code().join("runner_config.py").is_file()
    }

    pub fn has_runner_info(&self) -> bool {
        self.code().join("runner_info.py").is_file()
    }

    fn script(&self, rel: &str) -> String {
        self.code().join(rel).to_string_lossy().into_owned()
    }

    /// What `run.cmd` sets, plus the runner's own switches.
    pub fn env(&self) -> Vec<(String, String)> {
        vec![
            (
                "AUTOTAG_ROOT".into(),
                self.root.to_string_lossy().into_owned(),
            ),
            (
                "AUTOTAG_HOME".into(),
                self.home().to_string_lossy().into_owned(),
            ),
            (
                "AUTOTAG_DATA".into(),
                self.data().to_string_lossy().into_owned(),
            ),
            (
                "AUTOTAG_CONFIG".into(),
                self.data().join("config").to_string_lossy().into_owned(),
            ),
            ("AUTOTAG_WRITER".into(), "delta".into()),
            ("PYTHONUTF8".into(), "1".into()),
            ("PYTHONIOENCODING".into(), "utf-8".into()),
            (
                "HF_HOME".into(),
                self.hf_home().to_string_lossy().into_owned(),
            ),
            ("HF_HUB_OFFLINE".into(), "1".into()),
            ("AUTOTAG_RUNNER".into(), "1".into()),
        ]
    }

    pub fn stop_file(&self) -> PathBuf {
        self.data().join("config").join("stop")
    }

    fn history_path(&self) -> PathBuf {
        self.data().join("config").join("runner-history.json")
    }
}

// ── Runs ─────────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PassKind {
    Image,
    Video,
    Malform,
}

impl PassKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Malform => "malform",
        }
    }

    pub fn from_key(k: &str) -> Option<Self> {
        match k {
            "image" => Some(Self::Image),
            "video" => Some(Self::Video),
            "malform" => Some(Self::Malform),
            _ => None,
        }
    }

    fn state_file(self, install: &Install) -> PathBuf {
        install.data().join(self.key()).join("local-state.json")
    }

    fn ledger(self, install: &Install) -> PathBuf {
        match self {
            Self::Image => install.data().join("written.jsonl"),
            Self::Video => install.data().join("video").join("written.jsonl"),
            Self::Malform => install.data().join("malform-written.jsonl"),
        }
    }
}

/// What a pass looks at.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Scope {
    /// Every item the tagger has not tagged yet.
    #[default]
    New,
    /// Snapshot at click time. Only the job worker resolves the external ids.
    Selection {
        database: PathBuf,
        ids: Vec<phoenix_core::ItemId>,
    },
    /// The folder (and its subfolders) with this name.
    Folder(String),
    /// Items matching a Suzaku search (`tag:x rating:>=3`, …), not yet tagged.
    Search(String),
}

impl Scope {
    /// The search the tagger appends to its list query.
    pub fn dsl(&self) -> Result<Option<String>, String> {
        match self {
            Self::New | Self::Selection { .. } => Ok(None),
            Self::Folder(name) => {
                let name = name.trim();
                if name.is_empty() {
                    return Err("Enter a folder name".to_string());
                }
                if name.contains('"') {
                    return Err("A folder name cannot contain a double quote".to_string());
                }
                Ok(Some(format!("folder:\"{name}\"")))
            }
            Self::Search(q) => {
                let q = q.trim();
                if q.is_empty() {
                    return Err("Enter a search".to_string());
                }
                if q.contains(['\n', '\r']) {
                    return Err("A search is one line".to_string());
                }
                Ok(Some(q.to_string()))
            }
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::New => "all new items".to_string(),
            Self::Selection { ids, .. } => format!(
                "{} selected",
                crate::sidebar::format_count(ids.len() as u32)
            ),
            Self::Folder(n) => format!("folder “{}”", n.trim()),
            Self::Search(q) => format!("search “{}”", q.trim()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    /// An image or video pass. `new` starts a fresh pass; otherwise the unfinished one continues.
    Pass {
        kind: PassKind,
        new: bool,
        scope: Scope,
        limit: u32,
    },
    /// The malformation classifier over the items carrying `tag`.
    Malform {
        tag: String,
        limit: u32,
        write: bool,
    },
    /// Score a small spread of items and print the tags the mapper would write. Writes nothing.
    Dry { count: u32 },
    /// Remove what a run wrote, from the ledger (`dry` only counts).
    Rollback {
        kind: PassKind,
        since_ms: i64,
        until_ms: i64,
        dry: bool,
    },
    /// Create the python environment (`setup_env.ps1`).
    Setup,
}

impl Run {
    pub fn describe(&self) -> String {
        match self {
            Self::Pass {
                kind: PassKind::Image,
                scope,
                ..
            } => format!("Tag images: {}", scope.describe()),
            Self::Pass {
                kind: PassKind::Video,
                scope,
                ..
            } => format!("Tag videos: {}", scope.describe()),
            Self::Pass {
                kind: PassKind::Malform,
                ..
            } => "Malformation check".into(),
            Self::Malform { tag, .. } => format!("Malformation check: items tagged “{tag}”"),
            Self::Dry { count } => format!("Dry run on {count} items"),
            Self::Rollback { kind, dry, .. } => format!(
                "{} last {} run",
                if *dry {
                    "Preview rollback of"
                } else {
                    "Roll back"
                },
                kind.key()
            ),
            Self::Setup => "Set up the python environment".to_string(),
        }
    }

    /// Build the command. A selection is attached by `start` before launch.
    fn job_spec(&self, install: &Install) -> Result<JobSpec, String> {
        match install.status() {
            InstallStatus::Missing => {
                return Err(format!(
                    "The tagger is not installed at {}",
                    install.root.display()
                ));
            }
            InstallStatus::NeedsEnv if !matches!(self, Self::Setup) => {
                return Err("The tagger's python environment is not set up yet".to_string());
            }
            _ => {}
        }
        let mut env = install.env();
        let python = install.venv_python().to_string_lossy().into_owned();
        let mut spec = match self {
            Self::Pass {
                kind,
                new,
                scope,
                limit,
            } => {
                if *kind == PassKind::Malform {
                    return Err("Choose a tag for the malformation check".into());
                }
                if let Scope::Selection { ids, .. } = scope {
                    if !*new || ids.is_empty() {
                        return Err(
                            "Select files for a new pass or resume the saved selection.".into()
                        );
                    }
                    selection::require_support(install, *kind)?;
                }
                let script = install.script(&format!("{}/local_pass.py", kind.key()));
                let mut args = vec!["-X".to_string(), "utf8".to_string(), script];
                let mut resume = args.clone();
                if *new {
                    args.push("--new".to_string());
                }
                let dsl = scope.dsl()?;
                if dsl.is_some() && !install.has_runner_interface() {
                    return Err("This tagger build cannot limit a pass to a folder or search yet (it lacks the runner interface)".to_string());
                }
                // The panel owns all three values. A shell that ran a manual pass
                // earlier may still have filters set in the desktop environment.
                env.push(("AUTOTAG_SCOPE_DSL".into(), dsl.unwrap_or_default()));
                env.push(("AUTOTAG_LIMIT".into(), limit.to_string()));
                if !matches!(scope, Scope::Selection { .. }) {
                    env.push((selection::VARIABLE.into(), String::new()));
                }
                let stages = if *kind == PassKind::Image {
                    IMAGE_STAGES
                } else {
                    VIDEO_STAGES
                };
                let mut s = JobSpec::new(
                    PLUGIN_ID,
                    kind.key(),
                    &self.describe(),
                    &python,
                    std::mem::take(&mut args),
                );
                resume.shrink_to_fit();
                s.resume_args = Some(resume);
                s.stages = stages.iter().map(|s| s.to_string()).collect();
                if install.has_runner_interface() {
                    s.stop_file = Some(install.stop_file());
                }
                s
            }
            Self::Malform { tag, limit, write } => {
                let tag = tag.trim();
                if tag.is_empty() || tag.contains('"') {
                    return Err("Enter one tag name without double quotes".to_string());
                }
                let mut args = vec![
                    "-X".into(),
                    "utf8".into(),
                    install.script("malform_run.py"),
                    "run".into(),
                    "--tag".into(),
                    tag.to_string(),
                ];
                if *limit > 0 {
                    args.extend(["--limit".to_string(), limit.to_string()]);
                }
                if *write {
                    args.push("--write".into());
                }
                let mut s = JobSpec::new(
                    PLUGIN_ID,
                    "malform",
                    &self.describe(),
                    &python,
                    args.clone(),
                );
                if install.has_runner_interface() {
                    s.stop_file = Some(install.stop_file());
                }
                // Reuse the original limited selection. A newly filed item must not
                // displace a cached hit or extend the pass after a pause.
                if *limit > 0 && install.has_runner_interface() {
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos();
                    env.push((
                        "AUTOTAG_PASS_ID".into(),
                        format!("{}-{nanos}", std::process::id()),
                    ));
                    args.push("--resume".into());
                }
                s.resume_args = Some(args);
                s
            }
            Self::Dry { count } => {
                let args = vec![
                    "-X".into(),
                    "utf8".into(),
                    install.script("dry_run.py"),
                    count.max(&1).to_string(),
                ];
                JobSpec::new(PLUGIN_ID, "dry-run", &self.describe(), &python, args)
            }
            Self::Rollback {
                kind,
                since_ms,
                until_ms,
                dry,
            } => {
                let mut args = vec![
                    "-X".to_string(),
                    "utf8".to_string(),
                    install.script("rollback.py"),
                    "--since-ms".to_string(),
                    since_ms.to_string(),
                    "--until-ms".to_string(),
                    // Ledger windows are half-open. Keep writes in the job's final millisecond.
                    until_ms.saturating_add(1).to_string(),
                    "--ledger".to_string(),
                    kind.ledger(install).to_string_lossy().into_owned(),
                ];
                if *dry {
                    args.push("--dry".into());
                }
                JobSpec::new(
                    PLUGIN_ID,
                    if *dry { "rollback-preview" } else { "rollback" },
                    &self.describe(),
                    &python,
                    args,
                )
            }
            Self::Setup => {
                if !cfg!(windows) {
                    return Err(
                        "The environment setup script is for Windows (setup_env.ps1)".to_string(),
                    );
                }
                let script = install
                    .src()
                    .join("setup_env.ps1")
                    .to_string_lossy()
                    .into_owned();
                let args = vec![
                    "-NoProfile".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-File".into(),
                    script,
                ];
                let mut s =
                    JobSpec::new(PLUGIN_ID, "setup", &self.describe(), "powershell.exe", args);
                s.cwd = install.src();
                return Ok(s);
            }
        };
        spec.cwd = install.src();
        spec.env = env;
        Ok(spec)
    }

    fn start(
        self,
        mgr: &JobManager,
        install: &Install,
        library: Option<&Path>,
        plan: Option<String>,
        cancelled: &AtomicBool,
    ) -> Result<(), String> {
        let mut spec = self.job_spec(install)?;
        if let Some(root) = library {
            spec.env.push((
                "AUTOTAG_EXPECTED_LIBRARY".into(),
                root.to_str()
                    .ok_or("The library needs a UTF-8 path")?
                    .into(),
            ));
        } else if !matches!(self, Self::Setup) {
            return Err("Open a library before running the autotagger.".into());
        }
        if let Some(digest) = plan {
            spec.args.extend(["--expected-plan".into(), digest]);
        }
        if let Self::Pass {
            kind, new, scope, ..
        } = self
        {
            if !new && !can_continue(install, kind) {
                return Err("There is no saved work list to continue. Resume the original job or start a new pass.".into());
            }
            if let Scope::Selection { database, ids } = scope {
                let root = library.ok_or("Open the original library first.")?;
                return mgr.start_with_input(spec, selection::VARIABLE, cancelled, |file| {
                    selection::write_ids(&database, root, ids, file, cancelled)
                });
            }
        }
        if cancelled.load(Ordering::Acquire) {
            return Err("The library or tagger settings changed. Start again.".into());
        }
        mgr.start(spec)
    }
}

// ── State on disk ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassState {
    /// No pass state file.
    None,
    /// A pass is under way: the stages already finished.
    InProgress(Vec<String>),
    Complete,
}

pub fn pass_state(install: &Install, kind: PassKind) -> PassState {
    let Ok(text) = std::fs::read_to_string(kind.state_file(install)) else {
        return PassState::None;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return PassState::None;
    };
    let Some(map) = v.as_object() else {
        return PassState::None;
    };
    if map.contains_key("cleanup") {
        return PassState::Complete;
    }
    let order = if kind == PassKind::Image {
        IMAGE_STAGES
    } else {
        VIDEO_STAGES
    };
    let done: Vec<String> = order
        .iter()
        .filter(|s| map.contains_key(**s))
        .map(|s| s.to_string())
        .collect();
    PassState::InProgress(done)
}

/// A standalone Continue has no scope arguments. Never make it relist
/// the whole library or bypass the saved selection on the job card.
fn can_continue(install: &Install, kind: PassKind) -> bool {
    matches!(pass_state(install, kind), PassState::InProgress(done) if done.iter().any(|s| s == "list"))
        && install.data().join(kind.key()).join("todo.json").is_file()
        && !load_history(install)
            .last
            .get(kind.key())
            .is_some_and(|w| w.selection)
}

/// When the last image, video or malformation write pass ran (the window a rollback covers). Kept apart from the job record: a later dry run or
/// rollback replaces that.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunWindow {
    pub library: Option<PathBuf>,
    pub runs: u32,
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    pub scope: String,
    pub selection: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    pub last: BTreeMap<String, RunWindow>,
}

pub fn load_history(install: &Install) -> History {
    std::fs::read(install.history_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_history(install: &Install, h: &History) {
    let path = install.history_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_vec_pretty(h) {
        let _ = phoenix_core::atomic_fs::write(
            &path,
            &json,
            phoenix_core::atomic_fs::WriteOptions::DURABLE,
        );
    }
}

fn path_env<'a>(spec: &'a JobSpec, key: &str) -> Option<&'a Path> {
    spec.env
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .filter(|(_, v)| !v.is_empty())
        .map(|(_, v)| Path::new(v))
}

pub fn same_context(spec: &JobSpec, install: &Install, library: Option<&Path>) -> bool {
    library.is_some()
        && path_env(spec, "AUTOTAG_EXPECTED_LIBRARY") == library
        && path_env(spec, "AUTOTAG_ROOT") == Some(&install.root)
}

pub fn pending_selection(record: &JobRecord) -> bool {
    matches!(
        record.state,
        JobState::Paused | JobState::Interrupted | JobState::Failed
    ) && path_env(&record.spec, selection::VARIABLE).is_some()
}

/// The history window of a pass job (`None` for dry runs, rollbacks, setup, …).
pub fn window_of(record: &JobRecord) -> Option<(PassKind, RunWindow)> {
    let kind = PassKind::from_key(&record.spec.kind)?;
    if kind == PassKind::Malform && !record.spec.args.iter().any(|a| a == "--write") {
        return None;
    }
    Some((
        kind,
        RunWindow {
            library: path_env(&record.spec, "AUTOTAG_EXPECTED_LIBRARY").map(Path::to_owned),
            selection: path_env(&record.spec, selection::VARIABLE).is_some(),
            runs: record.runs,
            start_ms: record.started_ms,
            end_ms: if record.state.is_active() {
                None
            } else {
                record.ended_ms
            },
            scope: record.spec.label.clone(),
        },
    ))
}

/// Notes a pass job's window in the history file. `true` when the history changed.
pub fn note_job(install: &Install, record: &JobRecord) -> bool {
    let Some((kind, window)) = window_of(record) else {
        return false;
    };
    if path_env(&record.spec, "AUTOTAG_ROOT") != Some(&install.root) {
        return false;
    }
    // Start and end observations are written by independent workers. An old observation
    // must not reopen a completed window, erase a resume or overwrite a newer run.
    static HISTORY: Mutex<()> = Mutex::new(());
    let _guard = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = load_history(install);
    if h.last.get(kind.key()).is_some_and(|old| {
        (old.start_ms, old.runs, old.end_ms) >= (window.start_ms, window.runs, window.end_ms)
    }) {
        return false;
    }
    h.last.insert(kind.key().to_string(), window);
    save_history(install, &h);
    true
}

/// `12 items, 340 tags to remove (dry run)` from the rollback script.
pub fn parse_rollback_summary(log: &[String]) -> Option<(u64, u64)> {
    log.iter().rev().find_map(|l| {
        let l = l.trim();
        let (items, rest) = l.split_once(" items, ")?;
        let tags = rest.split_once(" tags to remove")?.0;
        Some((items.trim().parse().ok()?, tags.trim().parse().ok()?))
    })
}

// ── Schedule ─────────────────────────────────────────────────────────────────────────────────

pub fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

pub fn today(now: NaiveDateTime) -> String {
    format!("{:04}-{:02}-{:02}", now.year(), now.month(), now.day())
}

/// Whether the nightly pass should start now: switched on, past its time today, not yet started today.
pub fn schedule_due(p: &TaggerPrefs, now: NaiveDateTime) -> bool {
    let Some((h, m)) = parse_hhmm(&p.schedule_time) else {
        return false;
    };
    p.schedule_enabled && (now.hour(), now.minute()) >= (h, m) && p.last_scheduled != today(now)
}

/// How long until the schedule needs looking at again (a minute at most, so a clock change is noticed).
pub fn schedule_wait(p: &TaggerPrefs, now: NaiveDateTime) -> Duration {
    let Some((h, m)) = parse_hhmm(&p.schedule_time) else {
        return Duration::from_secs(60);
    };
    let secs_now = now.hour() * 3600 + now.minute() * 60 + now.second();
    let target = h * 3600 + m * 60;
    if target > secs_now && p.last_scheduled != today(now) {
        Duration::from_secs(u64::from(target - secs_now).clamp(1, 60))
    } else {
        Duration::from_secs(60)
    }
}

// ── Models ───────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Where {
    HfCache,
    /// A folder below `home\`.
    Dir(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Hf {
        repo: &'static str,
        patterns: &'static [&'static str],
        required: &'static [&'static str],
        dest: Where,
        gated: bool,
    },
    /// Not downloadable from here: a path below `home\` and how to get it.
    Manual {
        rel: &'static str,
        how: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelDef {
    pub id: &'static str,
    pub name: &'static str,
    pub role: &'static str,
    /// Rough download size (the real size is read from Hugging Face when the download starts).
    pub approx: &'static str,
    pub optional: bool,
    pub source: Source,
}

pub const MODELS: [ModelDef; 6] = [
    ModelDef {
        id: "wd",
        name: "WD EVA02-Large v3",
        role: "General tags and ratings",
        approx: "1.3 GB",
        optional: false,
        source: Source::Hf {
            repo: "SmilingWolf/wd-eva02-large-tagger-v3",
            patterns: &["model.safetensors", "config.json"],
            required: &["model.safetensors", "config.json"],
            dest: Where::HfCache,
            gated: false,
        },
    },
    ModelDef {
        id: "siglip",
        name: "SigLIP2 so400m",
        role: "Medium and setting tags (probes)",
        approx: "4.6 GB",
        optional: false,
        source: Source::Hf {
            repo: "google/siglip2-so400m-patch14-384",
            patterns: &["*.json", "*.safetensors", "*.model", "*.txt"],
            required: &["model.safetensors", "config.json", "tokenizer.json"],
            dest: Where::HfCache,
            gated: false,
        },
    },
    ModelDef {
        id: "pixai",
        name: "PixAI Tagger v0.9",
        role: "Characters and their series",
        approx: "1.3 GB",
        optional: false,
        source: Source::Hf {
            repo: "pixai-labs/pixai-tagger-v0.9",
            patterns: &[
                "model_v0.9.pth",
                "tags_v0.9_13k.json",
                "char_ip_map.json",
                "handler.py",
                "README.md",
            ],
            required: &["model_v0.9.pth", "tags_v0.9_13k.json", "char_ip_map.json"],
            dest: Where::Dir("models/pixai"),
            gated: true,
        },
    },
    ModelDef {
        id: "malform",
        name: "Malformation classifier",
        role: "Extra limbs, bad hands, duplicates",
        approx: "860 MB",
        optional: true,
        source: Source::Manual {
            rel: "models/malform/malform-classifier.pt",
            how: "Trained on the cluster, not published. Copy malform-classifier.pt from the machine that trained it into home\\models\\malform.",
        },
    },
    ModelDef {
        id: "insightface",
        name: "InsightFace buffalo_l",
        role: "Face matching (performer names)",
        approx: "630 MB",
        optional: true,
        source: Source::Manual {
            rel: "insightface",
            how: "Copy the insightface folder from the previous tagger install into home\\ (its download is not pinned here).",
        },
    },
    ModelDef {
        id: "qwen",
        name: "Qwen2-VL 2B",
        role: "Zero-shot malformation fallback",
        approx: "4.4 GB",
        optional: true,
        source: Source::Hf {
            repo: "Qwen/Qwen2-VL-2B-Instruct",
            patterns: &["*.json", "*.safetensors", "merges.txt"],
            required: &[
                "config.json",
                "model.safetensors.index.json",
                "model-00001-of-00002.safetensors",
                "model-00002-of-00002.safetensors",
            ],
            dest: Where::HfCache,
            gated: false,
        },
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelStatus {
    Installed { size: u64, version: String },
    Missing,
}

fn file_date(path: &Path) -> String {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .map(|t| {
            chrono::DateTime::<Local>::from(t)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default()
}

pub fn model_status(install: &Install, def: &ModelDef) -> ModelStatus {
    match def.source {
        Source::Hf {
            repo,
            required,
            dest: Where::HfCache,
            ..
        } => match model_download::find_in_cache(&install.hf_home(), repo, required) {
            Some((dir, size)) => ModelStatus::Installed {
                size,
                version: dir
                    .file_name()
                    .map(|n| n.to_string_lossy().chars().take(7).collect())
                    .unwrap_or_default(),
            },
            None => ModelStatus::Missing,
        },
        Source::Hf {
            required,
            dest: Where::Dir(rel),
            ..
        } => {
            let dir = install.home().join(rel);
            if required.iter().all(|r| dir.join(r).is_file()) {
                ModelStatus::Installed {
                    size: model_download::dir_size(&dir),
                    version: file_date(&dir.join(required[0])),
                }
            } else {
                ModelStatus::Missing
            }
        }
        Source::Manual { rel, .. } => {
            let path = install.home().join(rel);
            match std::fs::metadata(&path) {
                Ok(m) if m.is_file() => ModelStatus::Installed {
                    size: m.len(),
                    version: file_date(&path),
                },
                Ok(m) if m.is_dir() => ModelStatus::Installed {
                    size: model_download::dir_size(&path),
                    version: file_date(&path),
                },
                _ => ModelStatus::Missing,
            }
        }
    }
}

/// The download for `def`, `None` for models that are copied by hand.
pub fn download_request(
    install: &Install,
    def: &ModelDef,
    token: Option<String>,
) -> Option<model_download::Request> {
    match def.source {
        Source::Hf {
            repo,
            patterns,
            dest,
            ..
        } => Some(model_download::Request {
            repo: repo.to_string(),
            patterns: patterns.iter().map(|p| p.to_string()).collect(),
            dest: match dest {
                Where::HfCache => Dest::HfCache(install.hf_home()),
                Where::Dir(rel) => Dest::Dir(install.home().join(rel)),
            },
            token,
            base: model_download::HF_BASE.to_string(),
        }),
        Source::Manual { .. } => None,
    }
}

pub fn model_partial_bytes(install: &Install, def: &ModelDef) -> u64 {
    let Some(req) = download_request(install, def, None) else {
        return 0;
    };
    model_download::partial_bytes(&req.dest, &req.repo)
}

// ── Panel state ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Run,
    Thresholds,
    Labels,
    Folders,
    Models,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Run,
        Tab::Thresholds,
        Tab::Labels,
        Tab::Folders,
        Tab::Models,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Run => "Run",
            Self::Thresholds => "Thresholds",
            Self::Labels => "Labels",
            Self::Folders => "Folder rules",
            Self::Models => "Models",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScopeKind {
    #[default]
    New,
    Selection,
    Folder,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LabelFilter {
    #[default]
    All,
    Emit,
    Admit,
    Drop,
    Changed,
}

impl LabelFilter {
    pub const ALL: [LabelFilter; 5] = [
        Self::All,
        Self::Emit,
        Self::Admit,
        Self::Drop,
        Self::Changed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Emit => "Emit",
            Self::Admit => "Admit",
            Self::Drop => "Drop",
            Self::Changed => "Changed",
        }
    }
}

/// What a worker found out about the install.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub install: Install,
    pub status: InstallStatus,
    pub runner_interface: bool,
    pub selection_images: bool,
    pub selection_videos: bool,
    pub image_pass: PassState,
    pub video_pass: PassState,
    pub models: Vec<(&'static str, ModelStatus)>,
    pub partials: Vec<(&'static str, u64)>,
    pub history: History,
}

pub fn probe(install: &Install) -> Probe {
    Probe {
        install: install.clone(),
        status: install.status(),
        runner_interface: install.has_runner_interface(),
        selection_images: selection::supported(install, PassKind::Image),
        selection_videos: selection::supported(install, PassKind::Video),
        image_pass: pass_state(install, PassKind::Image),
        video_pass: pass_state(install, PassKind::Video),
        models: MODELS
            .iter()
            .map(|m| (m.id, model_status(install, m)))
            .collect(),
        partials: MODELS
            .iter()
            .map(|m| (m.id, model_partial_bytes(install, m)))
            .collect(),
        history: load_history(install),
    }
}

/// The tuning data of the panel, read off the UI thread.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub install: Install,
    pub info: Option<TaggerInfo>,
    pub info_error: Option<String>,
    pub labels: Arc<Vec<Label>>,
    pub label_error: Option<String>,
    pub folder_rules: Arc<Vec<(String, String, f64, u64)>>,
    pub cfg: TaggerConfig,
    pub config_error: Option<String>,
}

/// Runs `runner_info.py` (cheap: no model is loaded) and parses what it prints.
pub fn read_info(install: &Install) -> Result<TaggerInfo, String> {
    if !install.has_runner_info() {
        return Err("This tagger build has no runner interface yet, so its defaults cannot be read. Install the tagger update (branch runner-interface).".to_string());
    }
    let mut cmd = std::process::Command::new(install.venv_python());
    cmd.args(["-X", "utf8"])
        .arg(install.script("runner_info.py"))
        .current_dir(install.src())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in install.env() {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Cannot start the tagger's python: {e}"))?;
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let reader = std::thread::spawn(move || {
        let (mut o, mut e) = (String::new(), String::new());
        if let Some(s) = out.as_mut() {
            let _ = std::io::Read::read_to_string(s, &mut o);
        }
        if let Some(s) = err.as_mut() {
            let _ = std::io::Read::read_to_string(s, &mut e);
        }
        (o, e)
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if started.elapsed() > INFO_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("The tagger did not answer in time".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(e) => return Err(format!("Cannot wait for the tagger: {e}")),
        }
    };
    let (stdout, stderr) = reader.join().unwrap_or_default();
    if !status.success() {
        let last = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        return Err(format!(
            "The tagger could not read its configuration: {last}"
        ));
    }
    TaggerInfo::parse_output(&stdout)
}

pub fn load(install: &Install) -> Loaded {
    let (info, info_error) = match read_info(install) {
        Ok(i) => (Some(i), None),
        Err(e) => (None, Some(e)),
    };
    let (labels, label_error) = match tagger_config::read_labels(&install.root) {
        Ok(l) => (l, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let (cfg, config_error) = match tagger_config::load(&install.root) {
        Ok(c) => (c, None),
        Err(e) => (TaggerConfig::default(), Some(e)),
    };
    Loaded {
        install: install.clone(),
        info,
        info_error,
        labels: Arc::new(labels),
        label_error,
        folder_rules: Arc::new(tagger_config::read_folder_rules(&install.root)),
        cfg,
        config_error,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackTarget {
    pub kind: PassKind,
    pub window: RunWindow,
    pub install: Install,
}

impl RollbackTarget {
    fn matches(
        &self,
        install: &Install,
        library: Option<&Path>,
        kind: PassKind,
        start: i64,
        end: i64,
    ) -> bool {
        self.kind == kind
            && self.window.start_ms == start
            && self.window.end_ms == Some(end)
            && self.install == *install
            && library.is_some()
            && self.window.library.as_deref() == library
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RollbackStep {
    #[default]
    Idle,
    /// The preview job was started; its result decides what is offered next.
    Previewing {
        target: RollbackTarget,
        previous_runs: u32,
    },
    /// The preview finished: this many items / tags would change.
    Ready {
        target: RollbackTarget,
        items: u64,
        tags: u64,
        digest: String,
    },
}

#[derive(Clone)]
struct PendingStart {
    /// Only writes need to be cancelled on a library or permission change.
    context: Option<(Install, PathBuf)>,
    cancelled: Arc<AtomicBool>,
}

/// The Autotagger panel's state (one per window state).
#[derive(Clone)]
pub struct TaggerPanel {
    pub open: bool,
    pub tab: Tab,
    pub install_edit: TextEdit,
    pub probe: Option<Probe>,
    probe_slot: Slot<Probe>,
    pub probing: bool,
    pub loaded: Option<Loaded>,
    load_slot: Slot<Loaded>,
    pub loading: bool,
    /// The config being edited; saved with Save.
    pub cfg: TaggerConfig,
    save_slot: Slot<Result<(Option<PathBuf>, TaggerConfig), String>>,
    pub notice: Option<(bool, String)>,
    pub scope: ScopeKind,
    pub scope_edit: TextEdit,
    pub limit_edit: TextEdit,
    pub malform_tag_edit: TextEdit,
    pub malform_write: bool,
    pub dry_count: u32,
    pub label_search: TextEdit,
    pub label_filter: LabelFilter,
    pub label_page: usize,
    pub folder_key_edit: TextEdit,
    pub folder_char_edit: TextEdit,
    pub folder_search: TextEdit,
    pub token_edit: TextEdit,
    pub downloads: Vec<(&'static str, Download)>,
    pub pending_discard_download: Option<&'static str>,
    notified_inactive: std::collections::HashSet<&'static str>,
    pub rollback: RollbackStep,
    start_slot: Slot<Result<(), String>>,
    starting: Option<PendingStart>,
    /// The job revision last seen, so the panel repaints when a job moved.
    pub seen_revision: u64,
    /// A video pass waits for the scheduled image pass to finish.
    pub chain_videos: bool,
    /// A job was active at the last poll (to notice it ending).
    pub was_active: bool,
    /// The pass window last written to the history (so the file is only touched when it changes, off the UI thread).
    noted: Option<(PassKind, RunWindow)>,
}

impl Default for TaggerPanel {
    fn default() -> Self {
        Self {
            open: false,
            tab: Tab::Run,
            install_edit: TextEdit::new(""),
            probe: None,
            probe_slot: slot(),
            probing: false,
            loaded: None,
            load_slot: slot(),
            loading: false,
            cfg: TaggerConfig::default(),
            save_slot: slot(),
            notice: None,
            scope: ScopeKind::New,
            scope_edit: TextEdit::new(""),
            limit_edit: TextEdit::new(""),
            malform_tag_edit: TextEdit::new(""),
            malform_write: false,
            dry_count: 24,
            label_search: TextEdit::new(""),
            label_filter: LabelFilter::All,
            label_page: 0,
            folder_key_edit: TextEdit::new(""),
            folder_char_edit: TextEdit::new(""),
            folder_search: TextEdit::new(""),
            token_edit: TextEdit::new(""),
            downloads: Vec::new(),
            pending_discard_download: None,
            notified_inactive: std::collections::HashSet::new(),
            rollback: RollbackStep::Idle,
            start_slot: slot(),
            starting: None,
            seen_revision: 0,
            chain_videos: false,
            was_active: false,
            noted: None,
        }
    }
}

impl TaggerPanel {
    pub fn dirty(&self) -> bool {
        self.loaded.as_ref().is_some_and(|l| l.cfg != self.cfg)
    }

    /// Reads the install's status off-thread.
    pub fn begin_probe(&mut self, install: Install, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        if self.probing {
            return;
        }
        self.probing = true;
        let s = self.probe_slot.clone();
        spawn("suzaku-tagger-probe", move || {
            put(&s, probe(&install));
            if let Some(w) = wake {
                w();
            }
        });
    }

    /// Reads the tuning data off-thread (python `runner_info.py`, the label table, the config file).
    pub fn begin_load(&mut self, install: Install, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        if self.loading {
            return;
        }
        self.loading = true;
        let s = self.load_slot.clone();
        spawn("suzaku-tagger-load", move || {
            put(&s, load(&install));
            if let Some(w) = wake {
                w();
            }
        });
    }

    /// Validates and saves the working config off-thread.
    pub fn begin_save(&mut self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(loaded) = self.loaded.clone() else {
            return;
        };
        let cfg = self.cfg.clone();
        let s = self.save_slot.clone();
        self.notice = Some((true, "Saving…".to_string()));
        spawn("suzaku-tagger-save", move || {
            let result = tagger_config::save(
                &loaded.install.root,
                &cfg,
                loaded.info.as_ref(),
                Some(&loaded.labels),
            )
            .map(|backup| (backup, cfg));
            put(&s, result);
            if let Some(w) = wake {
                w();
            }
        });
    }

    pub fn starting(&self) -> bool {
        self.starting.is_some()
    }

    pub fn check_pending(&self, install: &Install, library: Option<&Path>, writable: bool) {
        if let Some(pending) = &self.starting
            && let Some((original, root)) = &pending.context
            && (!writable || original != install || Some(root.as_path()) != library)
        {
            pending.cancelled.store(true, Ordering::Release);
        }
    }

    fn start_worker(
        &mut self,
        context: Option<(Install, PathBuf)>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
        start: impl FnOnce(&AtomicBool) -> Result<(), String> + Send + 'static,
    ) {
        if self.starting() {
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.starting = Some(PendingStart {
            context,
            cancelled: cancelled.clone(),
        });
        self.notice = None;
        let s = self.start_slot.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("suzaku-job-start".into())
            .spawn(move || {
                put(&s, start(&cancelled));
                if let Some(w) = wake {
                    w();
                }
            })
        {
            self.starting = None;
            self.notice = Some((false, format!("Could not start the job worker. {e}")));
        }
    }

    /// Starts `run` on a worker (writing a scope file or spawning must not wait on the UI thread). The result shows as a notice.
    pub fn begin_run(
        &mut self,
        install: Install,
        run: Run,
        library: Option<PathBuf>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if self.starting() {
            return;
        }
        let mgr = plugin_jobs::global().clone();
        if mgr.inspect(PLUGIN_ID, pending_selection).unwrap_or(false) {
            self.notice = Some((
                false,
                "Resume or discard the saved selection before starting another job.".into(),
            ));
            return;
        }
        let mut expected_plan = None;
        if let Run::Rollback {
            kind,
            since_ms,
            until_ms,
            dry,
        } = &run
        {
            let target = self.probe.as_ref().and_then(|p| {
                let window = p.history.last.get(kind.key())?.clone();
                let t = RollbackTarget {
                    kind: *kind,
                    window,
                    install: p.install.clone(),
                };
                t.matches(&install, library.as_deref(), *kind, *since_ms, *until_ms)
                    .then_some(t)
            });
            let Some(target) = target else {
                self.notice = Some((
                    false,
                    "Reopen the original library and tagger before previewing rollback.".into(),
                ));
                self.rollback = RollbackStep::Idle;
                return;
            };
            if *dry {
                let previous_runs = mgr.inspect(PLUGIN_ID, |r| r.runs).unwrap_or(0);
                self.rollback = RollbackStep::Previewing {
                    target,
                    previous_runs,
                };
            } else {
                match std::mem::take(&mut self.rollback) {
                    RollbackStep::Ready {
                        target: preview,
                        digest,
                        ..
                    } if target == preview => expected_plan = Some(digest),
                    _ => {
                        self.notice = Some((
                            false,
                            "The pass changed. Preview the rollback again.".into(),
                        ));
                        return;
                    }
                }
            }
        } else {
            self.rollback = RollbackStep::Idle;
        }
        let context = match run {
            Run::Pass { .. }
            | Run::Malform { write: true, .. }
            | Run::Rollback { dry: false, .. } => {
                library.clone().map(|root| (install.clone(), root))
            }
            _ => None,
        };
        self.start_worker(context, wake, move |cancelled| {
            run.start(&mgr, &install, library.as_deref(), expected_plan, cancelled)
        });
    }

    pub fn begin_resume(
        &mut self,
        install: Install,
        record: JobRecord,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let tagger = record.spec.plugin_id == PLUGIN_ID;
        let context = path_env(&record.spec, "AUTOTAG_EXPECTED_LIBRARY")
            .map(|root| (install.clone(), root.to_owned()));
        self.start_worker(context, wake, move |cancelled| {
            plugin_jobs::global().resume_checked(&record, |input| {
                if tagger {
                    selection::check_resume(&install, &record, input)?;
                }
                if cancelled.load(Ordering::Acquire) {
                    return Err("The library or tagger settings changed. Resume again.".into());
                }
                Ok(())
            })
        });
    }

    /// Starts any job on a worker (a plugin's own command); the outcome shows as a notice.
    pub fn begin_spec(&mut self, spec: JobSpec, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.start_worker(None, wake, move |_| plugin_jobs::global().start(spec));
    }

    /// Applies finished worker results. `true` when something changed (repaint).
    pub fn drain(&mut self, install: &Install, wake: Option<Arc<dyn Fn() + Send + Sync>>) -> bool {
        let mut changed = false;
        if let Some(p) = take(&self.probe_slot) {
            self.probing = false;
            if p.install == *install {
                self.probe = Some(p);
            } else {
                self.begin_probe(install.clone(), wake.clone());
            }
            changed = true;
        }
        if let Some(l) = take(&self.load_slot) {
            self.loading = false;
            if l.install == *install {
                if self.loaded.is_none() || !self.dirty() {
                    self.cfg = l.cfg.clone();
                }
                if let Some(e) = &l.config_error {
                    self.notice = Some((false, e.clone()));
                }
                self.loaded = Some(l);
            } else {
                self.begin_load(install.clone(), wake.clone());
            }
            changed = true;
        }
        if let Some(r) = take(&self.save_slot) {
            match r {
                Ok((backup, saved)) => {
                    if let Some(l) = self.loaded.as_mut() {
                        l.cfg = saved;
                    }
                    self.notice = Some((
                        true,
                        match backup {
                            Some(b) => {
                                format!("Saved. The previous settings are kept in {}", b.display())
                            }
                            None => "Saved".to_string(),
                        },
                    ));
                }
                Err(e) => self.notice = Some((false, e)),
            }
            changed = true;
        }
        if let Some(r) = take(&self.start_slot) {
            self.starting = None;
            if let Err(e) = r {
                self.chain_videos = false;
                self.notice = Some((false, e));
                if matches!(self.rollback, RollbackStep::Previewing { .. }) {
                    self.rollback = RollbackStep::Idle;
                }
            }
            changed = true;
        }
        let mut need_probe = false;
        for (id, d) in &self.downloads {
            let p = d.progress();
            if !p.active() && self.notified_inactive.insert(*id) {
                need_probe = true;
            }
        }
        let before_len = self.downloads.len();
        // Keep Paused and Failed entries so the Models tab can show Resume/Retry, error
        // messages, and Discard… controls; drop Done and Cancelled entries.
        self.downloads.retain(|(id, d)| {
            let phase = d.progress().phase;
            let keep = matches!(
                phase,
                model_download::Phase::Resolving
                    | model_download::Phase::Downloading
                    | model_download::Phase::Paused
                    | model_download::Phase::Failed
            );
            if !keep {
                self.notified_inactive.remove(id);
                if self.pending_discard_download == Some(*id) {
                    self.pending_discard_download = None;
                }
            }
            keep
        });
        if need_probe || self.downloads.len() != before_len {
            // A finished, paused, or discarded download changes what is installed or partial.
            self.begin_probe(install.clone(), wake.clone());
            changed = true;
        }
        // The job moved: keep the history, resolve a rollback preview.
        let mgr = plugin_jobs::global();
        let rev = mgr.revision();
        if rev != self.seen_revision {
            self.seen_revision = rev;
            changed = true;
            if let Some(snap) = mgr.snapshot(PLUGIN_ID) {
                // The history file is written by a worker, and only when the pass's window changed (start / end).
                if let Some(w) = window_of(&snap.record)
                    && self.noted.as_ref() != Some(&w)
                {
                    self.noted = Some(w);
                    let inst = Install {
                        root: path_env(&snap.record.spec, "AUTOTAG_ROOT")
                            .unwrap_or(&install.root)
                            .to_owned(),
                    };
                    let (record, probes, wake) =
                        (snap.record.clone(), self.probe_slot.clone(), wake.clone());
                    spawn("suzaku-tagger-history", move || {
                        note_job(&inst, &record);
                        put(&probes, probe(&inst));
                        if let Some(w) = wake {
                            w();
                        }
                    });
                }
                if let RollbackStep::Previewing {
                    target,
                    previous_runs,
                } = &self.rollback
                    && snap.record.spec.kind == "rollback-preview"
                    && snap.record.runs > *previous_runs
                    && same_context(
                        &snap.record.spec,
                        &target.install,
                        target.window.library.as_deref(),
                    )
                {
                    match snap.record.state {
                        JobState::Succeeded => {
                            let digest = snap
                                .log_tail
                                .iter()
                                .rev()
                                .find_map(|l| l.strip_prefix("Rollback plan "))
                                .filter(|s| {
                                    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
                                });
                            self.rollback = match (parse_rollback_summary(&snap.log_tail), digest) {
                                (Some((items, tags)), Some(digest)) => RollbackStep::Ready {
                                    target: target.clone(),
                                    items,
                                    tags,
                                    digest: digest.to_string(),
                                },
                                _ => {
                                    self.notice = Some((false, "Could not verify the rollback plan. Update the tagger and try again.".into()));
                                    RollbackStep::Idle
                                }
                            };
                        }
                        JobState::Failed | JobState::Cancelled | JobState::Interrupted => {
                            self.rollback = RollbackStep::Idle
                        }
                        _ => {}
                    }
                }
            }
        }
        changed
    }

    pub fn download_for(&self, id: &str) -> Option<&Download> {
        self.downloads
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, d)| d)
    }

    pub fn partial_bytes_for(&self, id: &str) -> u64 {
        self.probe
            .as_ref()
            .and_then(|p| p.partials.iter().find(|(i, _)| *i == id).map(|(_, b)| *b))
            .unwrap_or(0)
    }

    pub fn pause_download(&mut self, id: &'static str) {
        if self.pending_discard_download == Some(id) {
            self.pending_discard_download = None;
        }
        if let Some(d) = self.download_for(id) {
            d.pause();
        }
    }

    pub fn request_discard_download(&mut self, id: &'static str) {
        self.pending_discard_download = Some(id);
    }

    pub fn cancel_discard_download(&mut self) {
        self.pending_discard_download = None;
    }

    pub fn discard_download(
        &mut self,
        install: &Install,
        id: &'static str,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if self.pending_discard_download == Some(id) {
            self.pending_discard_download = None;
        }
        let mut had_active = false;
        if let Some(d) = self.download_for(id)
            && d.progress().active()
        {
            d.discard();
            had_active = true;
        }
        if !had_active {
            self.downloads.retain(|(i, _)| *i != id);
            self.notified_inactive.remove(id);
            if let Some(def) = MODELS.iter().find(|m| m.id == id)
                && let Some(req) = download_request(install, def, None)
            {
                let inst = install.clone();
                let s = self.probe_slot.clone();
                spawn("suzaku-tagger-discard", move || {
                    model_download::remove_partials(&req.dest, &req.repo);
                    put(&s, probe(&inst));
                    if let Some(w) = wake {
                        w();
                    }
                });
            }
        }
    }

    pub fn start_download(
        &mut self,
        install: &Install,
        id: &'static str,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<(), String> {
        if self.download_for(id).is_some_and(|d| d.progress().active()) {
            return Err("It is already downloading".to_string());
        }
        self.downloads.retain(|(i, _)| *i != id);
        self.notified_inactive.remove(id);
        if self.pending_discard_download == Some(id) {
            self.pending_discard_download = None;
        }
        let def = MODELS.iter().find(|m| m.id == id).ok_or("Unknown model")?;
        let token = std::env::var("HF_TOKEN")
            .ok()
            .filter(|t| !t.is_empty())
            .or_else(|| {
                let t = self.token_edit.text.trim().to_string();
                (!t.is_empty()).then_some(t)
            });
        let req = download_request(install, def, token)
            .ok_or("This model is copied by hand, it cannot be downloaded here")?;
        let d = model_download::start(req, wake);
        self.downloads.push((id, d));
        Ok(())
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().name(name.to_string()).spawn(f);
}

/// The folder name to scope a pass to: the open folder's own name (the tagger matches folders by name, subfolders included).
pub fn local_now() -> NaiveDateTime {
    Local::now().naive_local()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::plugin_jobs::JobManager;
    use std::time::Instant;

    /// A stub tagger: the same layout, python scripts that print what the real ones print and touch nothing else.
    fn stub_install(dir: &Path, interface: bool) -> Install {
        let root = dir.join("autotag");
        let code = root.join("src/eagle-autotag");
        for sub in ["image", "video"] {
            std::fs::create_dir_all(code.join(sub)).unwrap();
        }
        std::fs::create_dir_all(root.join("home/venv/bin")).unwrap();
        let py = std::path::PathBuf::from(
            String::from_utf8(
                std::process::Command::new("sh")
                    .args(["-c", "command -v python3"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim(),
        );
        std::os::unix::fs::symlink(py, root.join("home/venv/bin/python")).unwrap();
        let pass = r#"
import os, sys, json, time
print(time.strftime("%Y-%m-%d %H:%M:%S"), "stage list", flush=True)
print("env", os.environ.get("AUTOTAG_ROOT") == %ROOT%, os.environ.get("PYTHONUTF8"), os.environ.get("HF_HUB_OFFLINE"), os.environ.get("AUTOTAG_SCOPE_DSL"), os.environ.get("AUTOTAG_LIMIT"), flush=True)
print("args", " ".join(sys.argv[1:]), flush=True)
print(time.strftime("%Y-%m-%d %H:%M:%S"), "stage score", flush=True)
for i in (10, 20):
    print(f"  [score]   wd {i}/20  5.0/s", flush=True)
"#
        .replace("%ROOT%", &format!("{:?}", root.to_string_lossy()));
        std::fs::write(code.join("image/local_pass.py"), &pass).unwrap();
        std::fs::write(code.join("video/local_pass.py"), &pass).unwrap();
        for f in ["malform_run.py", "dry_run.py", "rollback.py"] {
            std::fs::write(code.join(f), "import sys; print('ARGS', ' '.join(sys.argv[1:]))\nif '--dry' in sys.argv: print('5 items, 31 tags to remove (dry run)')\n").unwrap();
        }
        if interface {
            std::fs::write(code.join("runner_iface.py"), "").unwrap();
            std::fs::write(code.join("runner_config.py"), "").unwrap();
            std::fs::write(
                code.join("runner_info.py"),
                r#"import json; print("a warning"); print(json.dumps({"version":1,"config_path":"x","groups":["Clothing","Style"],"content_groups":["Clothing","Style"],"defaults":{"thresholds":{"Clothing":0.405,"Style":0.48},"photo_bonus":0.075,"character_threshold":{"wd":0.85,"pixai":0.85}},"malform":{"clone":{"tag":"ai: duplicated","default":0.95}},"malform_off":1.01}))"#,
            )
            .unwrap();
        }
        let vd = code.join("vocab_data");
        std::fs::create_dir_all(&vd).unwrap();
        std::fs::write(vd.join("wd_label_policy.tsv"), "raw_name\tcategory\tstatus\tlibrary_count\tfires_in_sample\nsolo\tgeneral\tEMIT\t1\t1\nlong_hair\tgeneral\tADMIT\t2\t0\n").unwrap();
        Install { root }
    }

    fn wait_state(m: &JobManager, want: JobState) -> plugin_jobs::JobSnapshot {
        let t = Instant::now();
        loop {
            if let Some(s) = m.snapshot(PLUGIN_ID)
                && s.record.state == want
            {
                return s;
            }
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "{:?}",
                m.snapshot(PLUGIN_ID).map(|s| (s.record.state, s.log_tail))
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn install_status_follows_the_files() {
        let d = tempfile::tempdir().unwrap();
        let i = Install {
            root: d.path().join("nothing"),
        };
        assert_eq!(i.status(), InstallStatus::Missing);
        let i = stub_install(d.path(), true);
        assert_eq!(i.status(), InstallStatus::Ready);
        std::fs::remove_file(i.venv_python()).unwrap();
        assert_eq!(i.status(), InstallStatus::NeedsEnv);
        // Only the setup run is possible then, and setup itself is a Windows script.
        let err = Run::Pass {
            kind: PassKind::Image,
            new: true,
            scope: Scope::New,
            limit: 0,
        }
        .job_spec(&i)
        .unwrap_err();
        assert!(err.contains("environment"), "{err}");
        assert!(Run::Setup.job_spec(&i).unwrap_err().contains("Windows"));
        assert!(
            Run::Setup
                .job_spec(&Install {
                    root: d.path().join("nothing")
                })
                .is_err()
        );
    }

    #[test]
    fn a_pass_job_has_the_run_cmd_environment_stages_and_resume_args() {
        let d = tempfile::tempdir().unwrap();
        let i = stub_install(d.path(), true);
        let run = Run::Pass {
            kind: PassKind::Image,
            new: true,
            scope: Scope::Folder("Kyoto 2025".into()),
            limit: 50,
        };
        let spec = run.job_spec(&i).unwrap();
        assert_eq!(spec.kind, "image");
        assert!(spec.args.last().unwrap() == "--new");
        assert!(
            !spec
                .resume_args
                .as_ref()
                .unwrap()
                .contains(&"--new".to_string()),
            "a resume must not start over"
        );
        assert_eq!(spec.stages, IMAGE_STAGES);
        assert_eq!(spec.stop_file, Some(i.stop_file()));
        let env: BTreeMap<_, _> = spec.env.iter().cloned().collect();
        assert_eq!(env["PYTHONUTF8"], "1");
        assert_eq!(env["HF_HUB_OFFLINE"], "1");
        assert_eq!(env["AUTOTAG_RUNNER"], "1");
        assert_eq!(env["AUTOTAG_WRITER"], "delta");
        assert_eq!(Path::new(&env["AUTOTAG_HOME"]), i.home());
        assert_eq!(Path::new(&env["AUTOTAG_DATA"]), i.data());
        assert_eq!(Path::new(&env["AUTOTAG_CONFIG"]), i.data().join("config"));
        assert_eq!(env["AUTOTAG_SCOPE_DSL"], "folder:\"Kyoto 2025\"");
        assert_eq!(env["AUTOTAG_LIMIT"], "50");
        assert!(env["HF_HOME"].ends_with("home/hf"));
        assert_eq!(spec.cwd, i.src());
    }

    #[test]
    fn scope_needs_the_runner_interface_and_a_sane_value() {
        let d = tempfile::tempdir().unwrap();
        let old = stub_install(d.path(), false);
        let scoped = Run::Pass {
            kind: PassKind::Image,
            new: true,
            scope: Scope::Search("tag:x".into()),
            limit: 0,
        };
        assert!(
            scoped
                .job_spec(&old)
                .unwrap_err()
                .contains("runner interface")
        );
        // Without scope an old tagger still runs, with no stop file (the runner falls back to terminating it).
        let plain = Run::Pass {
            kind: PassKind::Image,
            new: false,
            scope: Scope::New,
            limit: 0,
        }
        .job_spec(&old)
        .unwrap();
        assert_eq!(plain.stop_file, None);
        assert!(Scope::Folder("".into()).dsl().is_err());
        assert!(Scope::Folder("a\"b".into()).dsl().is_err());
        assert!(Scope::Search("a\nb".into()).dsl().is_err());
        assert_eq!(Scope::New.dsl(), Ok(None));
    }

    #[test]
    fn malform_dry_run_and_rollback_commands() {
        let d = tempfile::tempdir().unwrap();
        let i = stub_install(d.path(), true);
        assert!(
            Run::Malform {
                tag: " ".into(),
                limit: 0,
                write: false
            }
            .job_spec(&i)
            .is_err()
        );
        let m = Run::Malform {
            tag: "gfe".into(),
            limit: 100,
            write: true,
        }
        .job_spec(&i)
        .unwrap();
        assert!(m.args.ends_with(&[
            "run".into(),
            "--tag".into(),
            "gfe".into(),
            "--limit".into(),
            "100".into(),
            "--write".into()
        ]));
        assert_eq!(m.resume_args.as_ref().unwrap().last().unwrap(), "--resume");
        assert!(
            m.env
                .iter()
                .any(|(k, v)| k == "AUTOTAG_PASS_ID" && !v.is_empty())
        );
        assert!(
            Run::Malform {
                tag: r#"a" tag:"b"#.into(),
                limit: 0,
                write: true
            }
            .job_spec(&i)
            .is_err()
        );
        let dry = Run::Dry { count: 24 }.job_spec(&i).unwrap();
        assert!(
            dry.args.last().unwrap() == "24" && !dry.args.iter().any(|a| a == "--write"),
            "a dry run never writes"
        );
        let rb = Run::Rollback {
            kind: PassKind::Video,
            since_ms: 1_800_000_000_123,
            until_ms: 1_800_000_100_001,
            dry: true,
        }
        .job_spec(&i)
        .unwrap();
        let a = &rb.args;
        let at = |flag: &str| {
            a.iter()
                .position(|x| x == flag)
                .map(|p| a[p + 1].clone())
                .unwrap()
        };
        assert!(at("--ledger").ends_with("video/written.jsonl"));
        assert_eq!(at("--since-ms"), "1800000000123");
        assert_eq!(at("--until-ms"), "1800000100002");
        assert!(a.contains(&"--dry".to_string()));
        assert_eq!(rb.kind, "rollback-preview");
        let real = Run::Rollback {
            kind: PassKind::Image,
            since_ms: 1_800_000_000_000,
            until_ms: 1_800_000_100_000,
            dry: false,
        }
        .job_spec(&i)
        .unwrap();
        assert!(!real.args.contains(&"--dry".to_string()));
        assert!(at_ledger(&real).ends_with("data/written.jsonl"));
        let broken = Run::Rollback {
            kind: PassKind::Malform,
            since_ms: 1000,
            until_ms: 2000,
            dry: true,
        }
        .job_spec(&i)
        .unwrap();
        assert!(at_ledger(&broken).ends_with("data/malform-written.jsonl"));
        assert!(m.stop_file.is_some());
    }

    fn at_ledger(spec: &JobSpec) -> String {
        let p = spec.args.iter().position(|x| x == "--ledger").unwrap();
        spec.args[p + 1].clone()
    }

    #[test]
    fn a_stub_pass_runs_through_the_job_manager() {
        let d = tempfile::tempdir().unwrap();
        let i = stub_install(d.path(), true);
        let m = JobManager::new(d.path().join("jobs"));
        let spec = Run::Pass {
            kind: PassKind::Image,
            new: true,
            scope: Scope::Folder("Kyoto".into()),
            limit: 3,
        }
        .job_spec(&i)
        .unwrap();
        m.start(spec).unwrap();
        let s = wait_state(&m, JobState::Succeeded);
        assert_eq!(s.record.progress.stage, "score");
        assert_eq!(s.record.progress.stage_index, 3);
        assert_eq!((s.record.progress.done, s.record.progress.total), (20, 20));
        assert!(
            s.log_tail
                .iter()
                .any(|l| l.contains("env True 1 1 folder:\"Kyoto\" 3")),
            "{:?}",
            s.log_tail
        );
        assert!(
            s.log_tail
                .iter()
                .any(|l| l.ends_with("local_pass.py --new"))
                || s.log_tail.iter().any(|l| l.contains("--new")),
            "{:?}",
            s.log_tail
        );
    }

    #[test]
    fn pass_state_and_history_windows() {
        let d = tempfile::tempdir().unwrap();
        let i = stub_install(d.path(), true);
        assert_eq!(pass_state(&i, PassKind::Image), PassState::None);
        std::fs::create_dir_all(i.data().join("image")).unwrap();
        std::fs::write(
            i.data().join("image/local-state.json"),
            r#"{"list":"x","thumbs":"y"}"#,
        )
        .unwrap();
        assert_eq!(
            pass_state(&i, PassKind::Image),
            PassState::InProgress(vec!["list".into(), "thumbs".into()])
        );
        std::fs::write(
            i.data().join("image/local-state.json"),
            r#"{"list":"x","cleanup":"z"}"#,
        )
        .unwrap();
        assert_eq!(pass_state(&i, PassKind::Image), PassState::Complete);
        std::fs::write(i.data().join("image/local-state.json"), "not json").unwrap();
        assert_eq!(pass_state(&i, PassKind::Image), PassState::None);

        let mut rec = JobRecord {
            spec: Run::Pass {
                kind: PassKind::Image,
                new: true,
                scope: Scope::New,
                limit: 0,
            }
            .job_spec(&i)
            .unwrap(),
            state: JobState::Running,
            started_ms: 1000,
            ended_ms: None,
            progress: Default::default(),
            exit_code: None,
            error: None,
            runs: 1,
        };
        rec.spec
            .env
            .push(("AUTOTAG_EXPECTED_LIBRARY".into(), "/library-a".into()));
        assert!(same_context(&rec.spec, &i, Some(Path::new("/library-a"))));
        assert!(!same_context(&rec.spec, &i, Some(Path::new("/library-b"))));
        assert!(!same_context(&rec.spec, &i, None));
        let other = Install {
            root: d.path().join("other"),
        };
        assert!(!same_context(
            &rec.spec,
            &other,
            Some(Path::new("/library-a"))
        ));
        assert!(!note_job(&other, &rec));
        let running = rec.clone();
        assert!(note_job(&i, &rec));
        assert!(!note_job(&i, &rec), "unchanged");
        rec.state = JobState::Succeeded;
        rec.ended_ms = Some(5000);
        assert!(note_job(&i, &rec));
        assert!(
            !note_job(&i, &running),
            "late worker must not reopen a finished pass"
        );
        let target = RollbackTarget {
            kind: PassKind::Image,
            window: load_history(&i).last["image"].clone(),
            install: i.clone(),
        };
        assert!(target.matches(
            &i,
            Some(Path::new("/library-a")),
            PassKind::Image,
            1000,
            5000
        ));
        assert!(!target.matches(
            &other,
            Some(Path::new("/library-a")),
            PassKind::Image,
            1000,
            5000
        ));
        assert!(!target.matches(
            &i,
            Some(Path::new("/library-b")),
            PassKind::Image,
            1000,
            5000
        ));
        assert!(!target.matches(
            &i,
            Some(Path::new("/library-a")),
            PassKind::Image,
            1000,
            5001
        ));
        // A later dry run does not replace the image pass's window.
        let mut dry = rec.clone();
        dry.spec = Run::Dry { count: 5 }.job_spec(&i).unwrap();
        assert!(!note_job(&i, &dry));
        let h = load_history(&i);
        assert_eq!(h.last["image"].start_ms, 1000);
        assert_eq!(h.last["image"].end_ms, Some(5000));
        assert!(!h.last.contains_key("video"));
    }

    #[test]
    fn rollback_summary_is_read_from_the_log() {
        let log = vec![
            "a".to_string(),
            "5 items, 31 tags to remove (dry run)".to_string(),
            "later line".to_string(),
        ];
        assert_eq!(parse_rollback_summary(&log), Some((5, 31)));
        assert_eq!(parse_rollback_summary(&["nothing".to_string()]), None);
    }

    #[test]
    fn the_schedule_runs_once_a_day_after_its_time() {
        let at = |s: &str| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap();
        let mut p = TaggerPrefs {
            schedule_enabled: true,
            schedule_time: "02:30".into(),
            ..Default::default()
        };
        assert!(!schedule_due(&p, at("2026-12-14 02:29:59")));
        assert!(schedule_due(&p, at("2026-12-14 02:30:00")));
        assert!(
            schedule_due(&p, at("2026-12-14 23:00:00")),
            "a run missed at 02:30 still starts when the app is open later"
        );
        p.last_scheduled = "2026-12-14".into();
        assert!(!schedule_due(&p, at("2026-12-14 23:00:00")));
        assert!(schedule_due(&p, at("2026-12-15 02:30:00")));
        p.schedule_enabled = false;
        assert!(
            !schedule_due(&p, at("2026-12-15 12:00:00")),
            "off by default and when off"
        );
        assert!(!TaggerPrefs::default().schedule_enabled);
        p.schedule_enabled = true;
        p.schedule_time = "25:99".into();
        assert!(!schedule_due(&p, at("2026-12-15 12:00:00")));
        assert_eq!(parse_hhmm(" 3:05 "), Some((3, 5)));
        assert_eq!(parse_hhmm("noon"), None);
        let p = TaggerPrefs {
            schedule_enabled: true,
            schedule_time: "02:30".into(),
            ..Default::default()
        };
        assert_eq!(
            schedule_wait(&p, at("2026-12-14 02:29:50")),
            Duration::from_secs(10)
        );
        assert_eq!(
            schedule_wait(&p, at("2026-12-14 01:00:00")),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn models_are_detected_in_both_layouts() {
        let d = tempfile::tempdir().unwrap();
        let i = stub_install(d.path(), true);
        let status = |id: &str| model_status(&i, MODELS.iter().find(|m| m.id == id).unwrap());
        assert_eq!(status("wd"), ModelStatus::Missing);
        let snap = i
            .hf_home()
            .join("models--SmilingWolf--wd-eva02-large-tagger-v3/snapshots/abcdef0123456789");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join("model.safetensors"), vec![0u8; 1000]).unwrap();
        assert_eq!(
            status("wd"),
            ModelStatus::Missing,
            "config.json is required too"
        );
        std::fs::write(snap.join("config.json"), b"{}").unwrap();
        assert_eq!(
            status("wd"),
            ModelStatus::Installed {
                size: 1002,
                version: "abcdef0".into()
            }
        );
        assert_eq!(status("pixai"), ModelStatus::Missing);
        let px = i.home().join("models/pixai");
        std::fs::create_dir_all(&px).unwrap();
        for f in ["model_v0.9.pth", "tags_v0.9_13k.json", "char_ip_map.json"] {
            std::fs::write(px.join(f), b"x").unwrap();
        }
        assert!(matches!(
            status("pixai"),
            ModelStatus::Installed { size: 3, .. }
        ));
        assert_eq!(status("malform"), ModelStatus::Missing);
        std::fs::create_dir_all(i.home().join("models/malform")).unwrap();
        std::fs::write(
            i.home().join("models/malform/malform-classifier.pt"),
            vec![0u8; 7],
        )
        .unwrap();
        assert!(matches!(
            status("malform"),
            ModelStatus::Installed { size: 7, .. }
        ));
        // Downloads: only the Hugging Face models, into the right place.
        let wd = download_request(&i, &MODELS[0], None).unwrap();
        assert_eq!(wd.dest, Dest::HfCache(i.hf_home()));
        let px = download_request(&i, &MODELS[2], Some("t".into())).unwrap();
        assert_eq!(px.dest, Dest::Dir(i.home().join("models/pixai")));
        assert!(download_request(&i, &MODELS[3], None).is_none());
    }

    #[test]
    fn the_panel_loads_info_labels_and_config_and_saves_a_validated_config() {
        let d = tempfile::tempdir().unwrap();
        let i = stub_install(d.path(), true);
        let l = load(&i);
        assert!(l.info_error.is_none(), "{:?}", l.info_error);
        assert_eq!(
            l.info.as_ref().unwrap().content_groups,
            vec!["Clothing", "Style"],
            "warnings before the JSON are skipped"
        );
        assert_eq!(l.labels.len(), 2);
        assert!(l.config_error.is_none() && l.cfg.is_default());
        // An old tagger: the labels still load, the defaults say why they cannot.
        let old = stub_install(&d.path().join("old"), false);
        let l = load(&old);
        assert!(l.info.is_none() && l.info_error.unwrap().contains("runner interface"));
        assert_eq!(l.labels.len(), 2);
        // Saving goes through a worker and lands in drain().
        let mut panel = TaggerPanel {
            loaded: Some(load(&i)),
            ..Default::default()
        };
        panel.cfg.set_threshold("Clothing", 0.5, Some(0.405));
        panel.cfg.set_policy(
            "solo",
            tagger_config::Policy::Drop,
            tagger_config::Policy::Emit,
        );
        assert!(panel.dirty());
        panel.begin_save(None);
        let t = Instant::now();
        while !panel.drain(&i, None) {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            panel.notice.as_ref().map(|n| n.0),
            Some(true),
            "{:?}",
            panel.notice
        );
        assert!(!panel.dirty());
        assert_eq!(
            tagger_config::load(&i.root).unwrap().thresholds["Clothing"],
            0.5
        );
        // An invalid value is refused with the reason and nothing is written.
        panel.cfg.thresholds.insert("Clothing".into(), 3.0);
        panel.begin_save(None);
        while !panel.drain(&i, None) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(panel.notice.as_ref().map(|n| n.0), Some(false));
        assert_eq!(
            tagger_config::load(&i.root).unwrap().thresholds["Clothing"],
            0.5
        );
    }
}
