//! Long-running plugin jobs: a child process that outlives the panel that started it.
//!
//! Plugin hooks (`plugins.rs`) have a wall-clock timeout; a tagging pass runs for hours. A job is a separate model:
//!
//! - **One job per plugin** at a time ([`JobManager::start`] refuses a second one).
//! - The manager is process-global ([`global`]) and its threads do all the waiting, reading and parsing, so the UI
//!   thread only ever takes a short lock to copy a [`JobSnapshot`] (and never blocks on a pipe or a child).
//! - Progress is read from the child's output: `@@runner {json}` lines (the tagger's runner interface) and, for
//!   today's tagger and any other script, plain `stage X` / `wd 120/5000  52.7/s` lines ([`parse_line`]).
//! - **Pause** stops the child (a stop file asks it to end at the next stage boundary; after a grace period the whole
//!   process tree is terminated) and keeps the job resumable: the tagger resumes from its saved stage state when
//!   started again without `--new`. **Cancel** stops it for good.
//! - Every state change is saved to `<data>/plugin-jobs/<plugin>.json`; a job that was running when the app ended
//!   comes back as [`JobState::Interrupted`] and can be resumed.
//! - Cancel and normal shutdown stop the whole child process group via [`phoenix_proc::TreeChild`].
//!   Windows job objects also stop assigned children on a crash.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use phoenix_proc::TreeChild;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod input;

/// Lines of output kept for the panel's log tail.
pub const LOG_TAIL_LINES: usize = 200;
const MAX_LINE_CHARS: usize = 400;
/// Progress is saved to disk and the UI is woken at most this often.
const SAVE_EVERY: Duration = Duration::from_secs(5);
const WAKE_EVERY: Duration = Duration::from_millis(250);
/// After the stop file (or SIGTERM) the child gets this long before the tree is killed.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(20);
const KILL_AFTER_TERMINATE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(50);

/// The prefix of a machine-readable event line.
pub const EVENT_PREFIX: &str = "@@runner ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Running,
    /// A pause or cancel was asked for; the child is ending.
    Stopping,
    Paused,
    Succeeded,
    Failed,
    Cancelled,
    /// The app ended (or the child was killed from outside) while the job was running; resumable.
    Interrupted,
}

impl JobState {
    /// A child process exists (or is being stopped).
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Stopping)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Stopping => "Stopping…",
            Self::Paused => "Paused",
            Self::Succeeded => "Finished",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Interrupted => "Interrupted",
        }
    }
}

/// How to start (and restart) a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub plugin_id: String,
    /// What this run is, for the panel and for the rollback window (`image`, `video`, `malform`, `setup`, …).
    pub kind: String,
    pub label: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input: Option<input::JobInput>,
    /// Arguments of a resume after a pause or restart; `None` = the job cannot be resumed.
    pub resume_args: Option<Vec<String>>,
    /// Stage names in order, to number them (`stage 3 of 5`) when the child only prints `stage score`.
    pub stages: Vec<String>,
    /// A file the child checks at stage boundaries; created to ask for a graceful stop.
    pub stop_file: Option<PathBuf>,
    pub grace_secs: u64,
}

impl JobSpec {
    pub fn new(
        plugin_id: &str,
        kind: &str,
        label: &str,
        program: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.to_string(),
            kind: kind.to_string(),
            label: label.to_string(),
            program: program.into(),
            args,
            cwd: PathBuf::from("."),
            env: Vec::new(),
            input: None,
            resume_args: None,
            stages: Vec::new(),
            stop_file: None,
            grace_secs: DEFAULT_GRACE.as_secs(),
        }
    }
}

/// What the child last reported.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub stage: String,
    /// 1-based; 0 = unknown.
    pub stage_index: u32,
    pub stage_count: u32,
    /// A sub-task of the stage (`wd`, `siglip`, `pixai` while scoring).
    pub part: String,
    pub done: u64,
    pub total: u64,
    /// Items per second.
    pub rate: f64,
    pub eta_secs: Option<u64>,
    /// The latest notable line (`listed 1234 eligible …`, a pause reason, the failure).
    pub message: String,
}

impl Progress {
    /// 0..=1 of the current stage, `None` when the total is unknown.
    pub fn fraction(&self) -> Option<f32> {
        (self.total > 0).then(|| (self.done as f32 / self.total as f32).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub spec: JobSpec,
    pub state: JobState,
    /// First start of this job (kept across resumes; the rollback window starts here), unix ms.
    pub started_ms: i64,
    /// End of the last run (any state but active), unix ms.
    pub ended_ms: Option<i64>,
    pub progress: Progress,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    /// How often it was (re)started.
    pub runs: u32,
}

/// A copy of a job for the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct JobSnapshot {
    pub record: JobRecord,
    pub log_tail: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Intent {
    None = 0,
    Pause = 1,
    Cancel = 2,
}

struct Control {
    intent: AtomicU8,
    /// Kill the tree now, without the stop file or the grace period (the app is quitting).
    force: AtomicBool,
}

impl Control {
    fn intent(&self) -> Intent {
        match self.intent.load(Ordering::SeqCst) {
            1 => Intent::Pause,
            2 => Intent::Cancel,
            _ => Intent::None,
        }
    }
}

struct Entry {
    record: JobRecord,
    log: VecDeque<String>,
    control: Option<Arc<Control>>,
    last_save: Instant,
    last_wake: Instant,
    /// Bumped on every visible change; the UI repaints when it differs from what it drew.
    revision: u64,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

struct Inner {
    dir: PathBuf,
    closing: AtomicBool,
    entries: Mutex<Vec<(String, Entry)>>,
    waker: Mutex<Option<Waker>>,
}

/// Runs and remembers plugin jobs. Cheap to clone; clones share the jobs.
#[derive(Clone)]
pub struct JobManager {
    inner: Arc<Inner>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn record_path(dir: &Path, plugin_id: &str) -> PathBuf {
    dir.join(format!("{plugin_id}.json"))
}

fn log_path(dir: &Path, plugin_id: &str) -> PathBuf {
    dir.join(format!("{plugin_id}.log"))
}

fn write_record(dir: &Path, record: &JobRecord) -> std::io::Result<()> {
    let path = record_path(dir, &record.spec.plugin_id);
    phoenix_core::atomic_fs::write(
        &path,
        &serde_json::to_vec_pretty(record)?,
        phoenix_core::atomic_fs::WriteOptions::CACHE
            .private()
            .create_parent(),
    )
}

fn save_record(dir: &Path, record: &JobRecord) {
    let _ = write_record(dir, record);
}

fn valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl JobManager {
    /// A manager that keeps its records in `dir`. Records of jobs that were running come back `Interrupted`.
    pub fn new(dir: PathBuf) -> Self {
        let dir = std::path::absolute(&dir).unwrap_or(dir);
        let mut entries = Vec::new();
        if let Ok(read) = std::fs::read_dir(&dir) {
            for file in read.flatten() {
                let path = file.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(record) = std::fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<JobRecord>(&b).ok())
                else {
                    continue;
                };
                if !valid_plugin_id(&record.spec.plugin_id)
                    || path != record_path(&dir, &record.spec.plugin_id)
                {
                    continue;
                }
                let mut record = record;
                if record.state.is_active() {
                    record.state = JobState::Interrupted;
                    record.ended_ms = Some(record.ended_ms.unwrap_or_else(now_ms));
                    record.progress.message =
                        "Suzaku was closed while this was running".to_string();
                    save_record(&dir, &record);
                } else if matches!(record.progress.message.as_str(), "Starting…" | "Resuming…")
                {
                    // Older builds saved these placeholders as the completed job's result.
                    record.progress.message.clear();
                }
                let log = read_log_tail(&log_path(&dir, &record.spec.plugin_id));
                entries.push((record.spec.plugin_id.clone(), Entry::new(record, log, None)));
            }
        }
        Self {
            inner: Arc::new(Inner {
                dir,
                closing: AtomicBool::new(false),
                entries: Mutex::new(entries),
                waker: Mutex::new(None),
            }),
        }
    }

    /// The UI's repaint hook, called (throttled) when a job's state or progress changes.
    pub fn set_waker(&self, waker: Waker) {
        *lock(&self.inner.waker) = Some(waker);
    }

    fn wake(&self) {
        let waker = lock(&self.inner.waker).clone();
        if let Some(w) = waker {
            w();
        }
    }

    /// Starts a new job for `spec.plugin_id`. Errors when one is already running or stopping, or the process will not start.
    pub fn start(&self, spec: JobSpec) -> Result<(), String> {
        if !valid_plugin_id(&spec.plugin_id) || spec.input.is_some() {
            return Err("Not a valid plugin id".to_string());
        }
        let args = spec.args.clone();
        self.launch(spec, args, None, None)
    }

    #[cfg(all(test, unix))]
    pub fn resume(&self, plugin_id: &str) -> Result<(), String> {
        let snap = self
            .snapshot(plugin_id)
            .ok_or("There is nothing to resume")?;
        self.resume_checked(&snap.record, |_| Ok(()))
    }

    /// Check large inputs off-thread. Recheck the exact record when acquiring
    /// the slot so a discard or replacement while checking wins.
    pub fn resume_checked(
        &self,
        reviewed: &JobRecord,
        check: impl FnOnce(Option<&Path>) -> Result<(), String>,
    ) -> Result<(), String> {
        if !valid_plugin_id(&reviewed.spec.plugin_id)
            || !matches!(
                reviewed.state,
                JobState::Paused | JobState::Interrupted | JobState::Failed
            )
        {
            return Err("This job is no longer waiting to resume".to_string());
        }
        let args = reviewed
            .spec
            .resume_args
            .clone()
            .ok_or("This job cannot be resumed; start it again")?;
        let input = reviewed.spec.verified_input(&self.inner.dir)?;
        check(input.as_deref())?;
        self.launch(reviewed.spec.clone(), args, Some(reviewed), None)
    }

    fn launch(
        &self,
        spec: JobSpec,
        args: Vec<String>,
        resume: Option<&JobRecord>,
        staged: Option<(tempfile::NamedTempFile, &AtomicBool)>,
    ) -> Result<(), String> {
        let fresh = resume.is_none();
        let id = spec.plugin_id.clone();
        let control = Arc::new(Control {
            intent: AtomicU8::new(Intent::None as u8),
            force: AtomicBool::new(false),
        });
        // Take the slot first so two clicks cannot start two children.
        {
            let mut entries = lock(&self.inner.entries);
            if self.inner.closing.load(Ordering::Acquire) {
                return Err("Suzaku is closing".into());
            }
            let previous = entries
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, e)| &e.record);
            if resume.is_some() && previous != resume {
                return Err("This job changed. Check its status before resuming.".into());
            }
            if let Some(old) = previous {
                if old.state.is_active() {
                    return Err(format!("{} is already running", old.spec.label));
                }
                if fresh
                    && old.spec.input.is_some()
                    && matches!(
                        old.state,
                        JobState::Paused | JobState::Interrupted | JobState::Failed
                    )
                {
                    return Err(
                        "Resume or discard the saved selection before starting another job.".into(),
                    );
                }
            }
            let record = JobRecord {
                spec: spec.clone(),
                state: JobState::Running,
                started_ms: resume.map_or_else(now_ms, |r| r.started_ms),
                ended_ms: None,
                progress: if let Some(r) = resume {
                    let old = &r.progress;
                    Progress {
                        stage: old.stage.clone(),
                        stage_index: old.stage_index,
                        stage_count: old.stage_count,
                        ..Progress::default()
                    }
                } else {
                    Progress::default()
                },
                exit_code: None,
                error: None,
                runs: previous.map_or(1, |r| r.runs.saturating_add(1)),
            };
            let mut entry = Entry::new(record, VecDeque::new(), Some(control.clone()));
            if !fresh && let Some((_, old)) = entries.iter().find(|(i, _)| *i == id) {
                entry.log = old.log.clone();
            }
            let dir = &self.inner.dir;
            let input_path = spec.input_path(dir);
            let same_input =
                input_path.is_some() && previous.and_then(|r| r.spec.input_path(dir)) == input_path;
            if let Some((staged, cancelled)) = staged {
                // The library can change during the last flush, hash or wait for the slot.
                if cancelled.load(Ordering::Acquire) {
                    return Err("The selection run was cancelled.".into());
                }
                staged
                    .persist(input_path.as_ref().ok_or("Missing job input")?)
                    .map_err(|e| format!("Could not publish the selection. {e}"))?;
            }
            if let Err(e) = write_record(dir, &entry.record) {
                if fresh && !same_input {
                    spec.remove_input(dir);
                }
                return Err(format!("Could not save the job. {e}"));
            }
            if !same_input && let Some(old) = previous {
                old.spec.remove_input(dir);
            }
            match entries.iter_mut().find(|(i, _)| *i == id) {
                Some((_, slot)) => *slot = entry,
                None => entries.push((id.clone(), entry)),
            }
        }

        let mut cmd = Command::new(&spec.program);
        cmd.args(&args).current_dir(&spec.cwd);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        if let Some(stop) = &spec.stop_file {
            let _ = std::fs::remove_file(stop);
            cmd.env("AUTOTAG_STOP_FILE", stop);
        }
        let child = match TreeChild::spawn(&mut cmd) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("Could not start {}: {e}", spec.program.display());
                self.finish(&id, JobState::Failed, None, Some(msg.clone()));
                return Err(msg);
            }
        };
        let manager = self.clone();
        let thread_id = id.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("suzaku-job-{id}"))
            .spawn(move || manager.supervise(&thread_id, spec, child, control, fresh));
        if let Err(e) = spawned {
            // `child` went into the closure and is dropped (killed) with it.
            let msg = format!("Could not start the job's worker thread: {e}");
            self.finish(&id, JobState::Failed, None, Some(msg.clone()));
            return Err(msg);
        }
        self.wake();
        Ok(())
    }

    fn supervise(
        &self,
        id: &str,
        spec: JobSpec,
        mut child: TreeChild,
        control: Arc<Control>,
        fresh: bool,
    ) {
        let log_file = open_log(&self.inner.dir, id, fresh);
        let log_file = Arc::new(Mutex::new(log_file));
        let mut readers = Vec::new();
        let streams: Vec<Box<dyn std::io::Read + Send>> = [
            child
                .take_stdout()
                .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
            child
                .take_stderr()
                .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        .collect();
        for stream in streams {
            let manager = self.clone();
            let id = id.to_string();
            let log_file = log_file.clone();
            readers.push(std::thread::spawn(move || {
                for line in BufReader::new(stream).split(b'\n') {
                    let Ok(bytes) = line else { break };
                    let text = String::from_utf8_lossy(&bytes);
                    let line = clean_line(&text);
                    if line.is_empty() {
                        continue;
                    }
                    if let Some(f) = lock(&log_file).as_mut() {
                        let _ = writeln!(f, "{line}");
                    }
                    manager.on_line(&id, &line);
                }
            }));
        }

        let grace = Duration::from_secs(spec.grace_secs.max(1));
        let mut stop_at: Option<Instant> = None;
        let mut terminated_at: Option<Instant> = None;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(_) => break None,
            }
            if control.force.load(Ordering::SeqCst) {
                child.kill_tree();
            } else if control.intent() != Intent::None {
                let now = Instant::now();
                match stop_at {
                    None => {
                        stop_at = Some(now);
                        self.set_stopping(id);
                        match &spec.stop_file {
                            Some(stop) => {
                                let _ = std::fs::write(stop, b"stop");
                            }
                            None => child.terminate_tree(),
                        }
                    }
                    Some(t) if terminated_at.is_none() && now.duration_since(t) >= grace => {
                        terminated_at = Some(now);
                        child.terminate_tree();
                    }
                    Some(_) => {
                        if terminated_at
                            .is_some_and(|t| now.duration_since(t) >= KILL_AFTER_TERMINATE)
                        {
                            child.kill_tree();
                        }
                    }
                }
            }
            std::thread::sleep(POLL);
        };
        // Whatever the leader left behind dies with the handle; the readers then see end of file.
        let code = status.and_then(|s| s.code());
        drop(child);
        for r in readers {
            let _ = r.join();
        }
        if let Some(stop) = &spec.stop_file {
            let _ = std::fs::remove_file(stop);
        }
        let intent = control.intent();
        let (state, error) = match (intent, code) {
            (Intent::Cancel, _) => (JobState::Cancelled, None),
            (Intent::Pause, _) => (JobState::Paused, None),
            (Intent::None, Some(0)) => (JobState::Succeeded, None),
            // 143 = the child's own SIGTERM handler (resumable), also what a kill from outside looks like.
            (Intent::None, Some(143)) | (Intent::None, None) => (
                JobState::Interrupted,
                Some("The process was stopped from outside".to_string()),
            ),
            (Intent::None, Some(c)) => (JobState::Failed, Some(self.failure_text(id, c))),
        };
        self.finish(id, state, code, error);
        self.wake();
    }

    fn failure_text(&self, id: &str, code: i32) -> String {
        let entries = lock(&self.inner.entries);
        let last = entries
            .iter()
            .find(|(i, _)| i == id)
            .and_then(|(_, e)| {
                e.log
                    .iter()
                    .rev()
                    .find(|l| l.contains("FAILED") || l.contains("Error") || l.contains("error"))
                    .cloned()
            })
            .unwrap_or_default();
        if last.is_empty() {
            format!("Exited with code {code}")
        } else {
            format!("Exited with code {code}: {last}")
        }
    }

    fn set_stopping(&self, id: &str) {
        self.with_entry(id, |e| {
            if e.record.state == JobState::Running {
                e.record.state = JobState::Stopping;
            }
            e.touch(true);
        });
        self.wake();
    }

    fn finish(&self, id: &str, state: JobState, code: Option<i32>, error: Option<String>) {
        let dir = self.inner.dir.clone();
        let mut entries = lock(&self.inner.entries);
        let slot = match entries.iter_mut().find(|(i, _)| i == id) {
            Some((_, e)) => e,
            None => {
                // A start that failed before its entry existed (cannot happen: launch inserts first) — keep a record anyway.
                return;
            }
        };
        slot.record.state = state;
        slot.record.ended_ms = Some(now_ms());
        slot.record.exit_code = code;
        if let Some(err) = error {
            slot.record.progress.message = err.clone();
            slot.record.error = Some(err);
        }
        if state == JobState::Succeeded {
            if let Some(total) = Some(slot.record.progress.total).filter(|t| *t > 0) {
                slot.record.progress.done = total;
            }
            slot.record.progress.eta_secs = None;
        }
        slot.control = None;
        slot.touch(true);
        save_record(&dir, &slot.record);
        if matches!(state, JobState::Succeeded | JobState::Cancelled) {
            slot.record.spec.remove_input(&dir);
        }
    }

    fn on_line(&self, id: &str, line: &str) {
        let mut wake = false;
        self.with_entry(id, |e| {
            e.log.push_back(line.to_string());
            while e.log.len() > LOG_TAIL_LINES {
                e.log.pop_front();
            }
            let spec_stages = e.record.spec.stages.clone();
            if parse_line(line, &spec_stages, &mut e.record.progress) {
                e.revision += 1;
            }
            e.revision += 1;
            if e.last_wake.elapsed() >= WAKE_EVERY {
                e.last_wake = Instant::now();
                wake = true;
            }
            if e.last_save.elapsed() >= SAVE_EVERY {
                e.last_save = Instant::now();
                save_record(&self.inner.dir, &e.record);
            }
        });
        if wake {
            self.wake();
        }
    }

    fn with_entry<R>(&self, id: &str, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        let mut entries = lock(&self.inner.entries);
        entries.iter_mut().find(|(i, _)| i == id).map(|(_, e)| f(e))
    }

    /// Asks the job to stop at its next safe point and stay resumable.
    pub fn pause(&self, plugin_id: &str) -> Result<(), String> {
        self.request_stop(plugin_id, Intent::Pause)
    }

    /// Stops the job for good (an inactive paused/interrupted job is just closed).
    pub fn cancel(&self, plugin_id: &str) -> Result<(), String> {
        let inactive = self.with_entry(plugin_id, |e| {
            if e.record.state.is_active() {
                false
            } else {
                if matches!(
                    e.record.state,
                    JobState::Paused | JobState::Interrupted | JobState::Failed
                ) {
                    e.record.state = JobState::Cancelled;
                    e.record.ended_ms = Some(now_ms());
                    e.touch(true);
                    save_record(&self.inner.dir, &e.record);
                    e.record.spec.remove_input(&self.inner.dir);
                }
                true
            }
        });
        match inactive {
            None => Err("There is no such job".to_string()),
            Some(true) => {
                self.wake();
                Ok(())
            }
            Some(false) => self.request_stop(plugin_id, Intent::Cancel),
        }
    }

    fn request_stop(&self, plugin_id: &str, intent: Intent) -> Result<(), String> {
        let control = self
            .with_entry(plugin_id, |e| {
                e.control.clone().filter(|_| e.record.state.is_active())
            })
            .flatten()
            .ok_or("It is not running")?;
        // A pause never downgrades a cancel.
        let _ = control.intent.compare_exchange(
            Intent::None as u8,
            intent as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        if intent == Intent::Cancel {
            control.intent.store(Intent::Cancel as u8, Ordering::SeqCst);
        }
        self.set_stopping(plugin_id);
        Ok(())
    }

    /// Forgets the finished record of `plugin_id` (a finished, failed or cancelled run), so its panel starts clean.
    pub fn dismiss(&self, plugin_id: &str) {
        let mut entries = lock(&self.inner.entries);
        if let Some(pos) = entries
            .iter()
            .position(|(i, e)| i == plugin_id && !e.record.state.is_active())
        {
            let (_, entry) = entries.remove(pos);
            entry.record.spec.remove_input(&self.inner.dir);
            let _ = std::fs::remove_file(record_path(&self.inner.dir, plugin_id));
        }
    }

    pub fn snapshot(&self, plugin_id: &str) -> Option<JobSnapshot> {
        self.snapshot_tail(plugin_id, LOG_TAIL_LINES)
    }

    /// Polling a job should not copy its command or log on every frame. The
    /// closure runs under the manager lock and must not call the manager.
    pub fn inspect<R>(&self, plugin_id: &str, read: impl FnOnce(&JobRecord) -> R) -> Option<R> {
        self.with_entry(plugin_id, |entry| read(&entry.record))
    }

    /// Only copy output lines the panel is about to display.
    pub fn snapshot_tail(&self, plugin_id: &str, lines: usize) -> Option<JobSnapshot> {
        lock(&self.inner.entries)
            .iter()
            .find(|(i, _)| i == plugin_id)
            .map(|(_, e)| JobSnapshot {
                record: e.record.clone(),
                log_tail: e
                    .log
                    .range(e.log.len().saturating_sub(lines)..)
                    .cloned()
                    .collect(),
            })
    }

    /// Jobs with a live child.
    pub fn active_count(&self) -> usize {
        lock(&self.inner.entries)
            .iter()
            .filter(|(_, e)| e.record.state.is_active())
            .count()
    }

    /// Changes whenever anything visible about any job changed (cheap for the UI to compare).
    pub fn revision(&self) -> u64 {
        lock(&self.inner.entries)
            .iter()
            .map(|(_, e)| e.revision)
            .sum()
    }

    /// Stop immediately on quit. Preserve a prior cancellation, otherwise pause for the next start.
    pub fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        let controls: Vec<Arc<Control>> = lock(&self.inner.entries)
            .iter()
            .filter(|(_, e)| e.record.state.is_active())
            .filter_map(|(_, e)| e.control.clone())
            .collect();
        for c in &controls {
            let _ = c.intent.compare_exchange(
                Intent::None as u8,
                Intent::Pause as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            c.force.store(true, Ordering::SeqCst);
        }
        let has_live_active = || {
            lock(&self.inner.entries)
                .iter()
                .any(|(_, e)| e.record.state.is_active() && e.control.is_some())
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while has_live_active() && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
    }

    /// Puts a job record into the list without a process (headless snapshot scenes only; nothing is saved).
    pub fn insert_demo(&self, record: JobRecord, log: Vec<String>) {
        let id = record.spec.plugin_id.clone();
        let entry = Entry::new(record, log.into(), None);
        let mut entries = lock(&self.inner.entries);
        match entries.iter_mut().find(|(i, _)| *i == id) {
            Some((_, slot)) => *slot = entry,
            None => entries.push((id, entry)),
        }
    }
}

impl Entry {
    fn new(record: JobRecord, log: VecDeque<String>, control: Option<Arc<Control>>) -> Self {
        Self {
            record,
            log,
            control,
            last_save: Instant::now(),
            last_wake: Instant::now(),
            revision: 1,
        }
    }

    fn touch(&mut self, _force: bool) {
        self.revision += 1;
        self.last_wake = Instant::now();
    }
}

fn open_log(dir: &Path, id: &str, fresh: bool) -> Option<std::fs::File> {
    std::fs::create_dir_all(dir).ok()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true);
    if fresh {
        opts.write(true).truncate(true);
    } else {
        opts.append(true);
    }
    opts.open(log_path(dir, id)).ok()
}

fn read_log_tail(path: &Path) -> VecDeque<String> {
    // The log can cover millions of files. Each line we write is capped at
    // MAX_LINE_CHARS Unicode scalars plus an ellipsis and newline.
    const MAX_BYTES: u64 = ((4 * MAX_LINE_CHARS + 4) * LOG_TAIL_LINES) as u64;
    let Ok(mut file) = std::fs::File::open(path) else {
        return VecDeque::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return VecDeque::new();
    };
    if file
        .seek(SeekFrom::Start(len.saturating_sub(MAX_BYTES)))
        .is_err()
    {
        return VecDeque::new();
    }
    let mut buf = Vec::new();
    if file.take(MAX_BYTES).read_to_end(&mut buf).is_err() {
        return VecDeque::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = VecDeque::new();
    for line in text
        .lines()
        .rev()
        .map(clean_line)
        .filter(|l| !l.is_empty())
        .take(LOG_TAIL_LINES)
    {
        lines.push_front(line);
    }
    lines
}

/// One output line without control characters, carriage returns or an unbounded length.
fn clean_line(raw: &str) -> String {
    let line: String = raw
        .trim_end_matches(['\r', '\n'])
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect();
    let line = line.trim();
    if line.chars().count() > MAX_LINE_CHARS {
        let cut: String = line.chars().take(MAX_LINE_CHARS).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

// ── Progress parsing ─────────────────────────────────────────────────────────────────────────

/// Updates `p` from one output line. `stages` numbers `stage X` lines. `true` when `p` changed.
pub fn parse_line(line: &str, stages: &[String], p: &mut Progress) -> bool {
    if let Some(json) = line.strip_prefix(EVENT_PREFIX) {
        return parse_event(json, p);
    }
    let body = strip_timestamp(line);
    if let Some(stage) = body.strip_prefix("stage ") {
        let stage = stage.trim();
        if !stage.is_empty() && !stage.contains(' ') {
            set_stage(p, stage, stages);
            return true;
        }
    }
    for marker in [
        "PAUSED in ",
        "FAILED:",
        "stopped by SIGTERM",
        "stopped on request",
    ] {
        if body.contains(marker) {
            p.message = body.to_string();
            return true;
        }
    }
    // Scoring lines (`  [score]   wd 120/5000  52.7/s`), the sub-task announcement (`wd: 5000 to score (0 cached)`) and any
    // other `done/total` the child prints.
    let text = body.trim_start_matches("[score]").trim();
    if let Some((part, rest)) = text.split_once(": ")
        && let Some(total) = rest
            .split_whitespace()
            .next()
            .and_then(|n| n.parse::<u64>().ok())
        && rest.contains("to score")
        && part.chars().all(|c| c.is_ascii_alphanumeric())
    {
        p.part = part.to_string();
        p.done = 0;
        p.total = total;
        p.rate = 0.0;
        p.eta_secs = None;
        return true;
    }
    let mut tokens = text.split_whitespace();
    let first = tokens.next().unwrap_or("");
    let (part, frac) = if first.contains('/') {
        ("", first)
    } else {
        (first, tokens.next().unwrap_or(""))
    };
    if let Some((d, t)) = frac.split_once('/')
        && let (Ok(done), Ok(total)) = (d.parse::<u64>(), t.parse::<u64>())
        && total > 0
        && (part.is_empty() || part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        if !part.is_empty() {
            p.part = part.to_string();
        }
        p.done = done;
        p.total = total;
        for t in tokens {
            if let Some(rate) = t.strip_suffix("/s").and_then(|r| r.parse::<f64>().ok()) {
                p.rate = rate;
            }
        }
        p.eta_secs =
            (p.rate > 0.0 && total > done).then(|| ((total - done) as f64 / p.rate) as u64);
        return true;
    }
    if body.starts_with("listed ")
        || body.starts_with("thumbnails cached")
        || body.starts_with("wrote ")
        || body.contains("coverage ok")
    {
        p.message = body.to_string();
        return true;
    }
    false
}

fn set_stage(p: &mut Progress, stage: &str, stages: &[String]) {
    p.stage = stage.to_string();
    p.stage_count = stages.len() as u32;
    p.stage_index = stages
        .iter()
        .position(|s| s == stage)
        .map(|i| i as u32 + 1)
        .unwrap_or(p.stage_index);
    p.part.clear();
    p.done = 0;
    p.total = 0;
    p.rate = 0.0;
    p.eta_secs = None;
}

fn parse_event(json: &str, p: &mut Progress) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return false;
    };
    let num = |k: &str| v.get(k).and_then(Value::as_u64);
    match v.get("t").and_then(Value::as_str) {
        Some("stage") => {
            p.stage = v
                .get("stage")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            p.stage_index = num("index").unwrap_or(0) as u32;
            p.stage_count = num("count").unwrap_or(0) as u32;
            p.part.clear();
            p.done = 0;
            p.total = 0;
            p.rate = 0.0;
            p.eta_secs = None;
            true
        }
        Some("progress") => {
            if let Some(s) = v.get("stage").and_then(Value::as_str) {
                p.stage = s.to_string();
            }
            p.part = v
                .get("part")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            p.done = num("done").unwrap_or(0);
            p.total = num("total").unwrap_or(0);
            p.rate = v.get("rate").and_then(Value::as_f64).unwrap_or(0.0);
            p.eta_secs = num("eta_s");
            true
        }
        Some("note") => {
            p.message = v
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(MAX_LINE_CHARS)
                .collect();
            true
        }
        _ => false,
    }
}

/// The line without a leading `YYYY-MM-DD HH:MM:SS ` stamp.
fn strip_timestamp(line: &str) -> &str {
    let b = line.as_bytes();
    let stamped = b.len() > 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && b[..4].iter().all(u8::is_ascii_digit);
    if stamped {
        line[20..].trim_start()
    } else {
        line.trim_start()
    }
}

/// `1h 23m`, `4m 05s`, `12s`.
pub fn format_duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// The process-wide manager (records in `<data>/plugin-jobs`).
pub fn global() -> &'static JobManager {
    static MANAGER: OnceLock<JobManager> = OnceLock::new();
    MANAGER.get_or_init(|| {
        // Tests never read or write the real user's job records.
        #[cfg(test)]
        let dir =
            std::env::temp_dir().join(format!("suzaku-test-plugin-jobs-{}", std::process::id()));
        #[cfg(not(test))]
        let dir = crate::plugins::plugins_dir()
            .and_then(|p| p.parent().map(|d| d.join("plugin-jobs")))
            .unwrap_or_else(|| std::env::temp_dir().join("suzaku-plugin-jobs"));
        JobManager::new(dir)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> Progress {
        Progress::default()
    }

    fn stages() -> Vec<String> {
        ["list", "thumbs", "score", "write", "cleanup"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn stage_lines_number_the_stage() {
        let mut pr = p();
        assert!(parse_line(
            "2026-12-14 02:10:11 stage score",
            &stages(),
            &mut pr
        ));
        assert_eq!(
            (pr.stage.as_str(), pr.stage_index, pr.stage_count),
            ("score", 3, 5)
        );
        // A new stage clears the previous stage's counters.
        pr.done = 5;
        pr.total = 9;
        parse_line("2026-12-14 02:10:12 stage write", &stages(), &mut pr);
        assert_eq!((pr.stage_index, pr.done, pr.total), (4, 0, 0));
    }

    #[test]
    fn scoring_lines_give_part_done_total_rate_and_eta() {
        let mut pr = p();
        parse_line(
            "2026-12-14 02:11:00   [score] wd: 5000 to score (0 cached)",
            &[],
            &mut pr,
        );
        assert_eq!((pr.part.as_str(), pr.total), ("wd", 5000));
        parse_line(
            "2026-12-14 02:11:30   [score]   wd 1200/5000  50.0/s",
            &[],
            &mut pr,
        );
        assert_eq!((pr.part.as_str(), pr.done, pr.total), ("wd", 1200, 5000));
        assert_eq!(pr.rate, 50.0);
        assert_eq!(pr.eta_secs, Some(76));
        assert_eq!(pr.fraction(), Some(0.24));
        parse_line("  [score]   siglip 10/20  3.5/s", &[], &mut pr);
        assert_eq!((pr.part.as_str(), pr.done, pr.total), ("siglip", 10, 20));
    }

    #[test]
    fn bare_fractions_and_noise() {
        let mut pr = p();
        assert!(parse_line("123/456", &[], &mut pr));
        assert_eq!((pr.done, pr.total), (123, 456));
        assert!(!parse_line(
            "loading model weights from /some/path 1/0",
            &[],
            &mut pr
        ));
        assert!(!parse_line("a/b", &[], &mut pr));
        assert!(!parse_line("", &[], &mut pr));
        // A path with a slash is not a fraction.
        assert!(!parse_line("copied D:/x/y", &[], &mut pr));
    }

    #[test]
    fn event_lines_win() {
        let mut pr = p();
        assert!(parse_line(
            r#"@@runner {"v":1,"t":"stage","kind":"image","stage":"score","index":3,"count":5}"#,
            &[],
            &mut pr
        ));
        assert_eq!(
            (pr.stage.as_str(), pr.stage_index, pr.stage_count),
            ("score", 3, 5)
        );
        assert!(parse_line(
            r#"@@runner {"v":1,"t":"progress","stage":"score","part":"wd","done":10,"total":100,"rate":2.5,"eta_s":36}"#,
            &[],
            &mut pr
        ));
        assert_eq!(
            (pr.done, pr.total, pr.rate, pr.eta_secs),
            (10, 100, 2.5, Some(36))
        );
        assert!(parse_line(
            r#"@@runner {"v":1,"t":"note","text":"hello"}"#,
            &[],
            &mut pr
        ));
        assert_eq!(pr.message, "hello");
        assert!(!parse_line("@@runner not json", &[], &mut pr));
        assert!(!parse_line(r#"@@runner {"t":"future-kind"}"#, &[], &mut pr));
    }

    #[test]
    fn pause_and_failure_lines_become_the_message() {
        let mut pr = p();
        parse_line(
            "2026-12-14 03:00:00 PAUSED in write: suzakud: connection refused; retrying in 5 min",
            &[],
            &mut pr,
        );
        assert!(pr.message.starts_with("PAUSED in write"));
    }

    #[test]
    fn clean_line_strips_controls_and_caps_length() {
        assert_eq!(clean_line("a\u{1b}[0mb\r\n"), "a[0mb");
        assert!(clean_line(&"x".repeat(1000)).chars().count() <= MAX_LINE_CHARS + 1);
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(5), "5s");
        assert_eq!(format_duration(245), "4m 05s");
        assert_eq!(format_duration(3_900), "1h 05m");
    }

    // ── Process behaviour ──────────────────────────────────────────────────────────────────

    fn manager() -> (JobManager, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (JobManager::new(dir.path().join("jobs")), dir)
    }

    #[cfg(unix)]
    fn sh(plugin: &str, script: &str) -> JobSpec {
        let mut s = JobSpec::new(
            plugin,
            "test",
            "Test job",
            "sh",
            vec!["-c".into(), script.into()],
        );
        s.stages = stages();
        s.grace_secs = 1;
        s
    }

    fn wait_for(m: &JobManager, plugin: &str, pred: impl Fn(&JobSnapshot) -> bool) -> JobSnapshot {
        let t = Instant::now();
        loop {
            if let Some(s) = m.snapshot(plugin)
                && pred(&s)
            {
                return s;
            }
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "timed out; now {:?}",
                m.snapshot(plugin).map(|s| (s.record.state, s.log_tail))
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_runs_to_success_with_progress_and_log() {
        let (m, _d) = manager();
        let script = "echo '2026-12-14 02:00:00 stage list'; echo '2026-12-14 02:00:01 stage score'; \
                      echo '  [score]   wd 50/100  10.0/s'; echo 'warning on stderr' >&2; echo 'wd 100/100  10.0/s'";
        let start = Instant::now();
        m.start(sh("t1", script)).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "start must not wait for the job"
        );
        let s = wait_for(&m, "t1", |s| s.record.state == JobState::Succeeded);
        assert_eq!(s.record.progress.stage, "score");
        assert_eq!(
            (s.record.progress.done, s.record.progress.total),
            (100, 100)
        );
        assert_eq!(s.record.exit_code, Some(0));
        assert!(
            s.log_tail.iter().any(|l| l == "warning on stderr"),
            "stderr is part of the log: {:?}",
            s.log_tail
        );
        assert!(s.record.ended_ms.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn one_job_per_plugin() {
        let (m, _d) = manager();
        m.start(sh("t2", "sleep 30")).unwrap();
        let err = m.start(sh("t2", "echo second")).unwrap_err();
        assert!(err.contains("already running"), "{err}");
        // Another plugin is independent.
        m.start(sh("t2b", "echo other")).unwrap();
        wait_for(&m, "t2b", |s| s.record.state == JobState::Succeeded);
        m.cancel("t2").unwrap();
        wait_for(&m, "t2", |s| s.record.state == JobState::Cancelled);
    }

    #[cfg(unix)]
    #[test]
    fn failure_keeps_the_exit_code_and_the_reason() {
        let (m, _d) = manager();
        m.start(sh(
            "t3",
            "echo '2026-12-14 02:00:00 FAILED: no free GPU memory'; exit 1",
        ))
        .unwrap();
        let s = wait_for(&m, "t3", |s| s.record.state == JobState::Failed);
        assert_eq!(s.record.exit_code, Some(1));
        assert!(s.record.error.unwrap().contains("no free GPU memory"));
    }

    // The test binary doubles as the plugin and the worker it starts. File locks
    // survive until the corresponding process exits, including on Windows, where
    // /proc is unavailable. No lookup or termination by a possibly reused PID.
    const CHILD_TEST: &str = "plugin_jobs::tests::job_test_process";

    #[test]
    fn job_test_process() {
        let Some(dir) = std::env::var_os("SUZAKU_JOB_TEST_DIR").map(PathBuf::from) else {
            return;
        };
        let worker = std::env::var_os("SUZAKU_JOB_TEST_WORKER").is_some();
        let lock =
            std::fs::File::create(dir.join(if worker { "worker" } else { "leader" })).unwrap();
        lock.lock().unwrap();
        if worker {
            std::thread::sleep(Duration::from_secs(35));
        } else {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CHILD_TEST])
                .env("SUZAKU_JOB_TEST_WORKER", "1")
                .status()
                .unwrap();
        }
    }

    fn tree_stops(shutdown: bool) {
        let (m, dir) = manager();
        let mut spec = JobSpec::new(
            "tree",
            "test",
            "Test tree",
            std::env::current_exe().unwrap(),
            vec!["--exact".into(), CHILD_TEST.into()],
        );
        spec.env.push((
            "SUZAKU_JOB_TEST_DIR".into(),
            dir.path().to_str().unwrap().into(),
        ));
        let locked = |file| {
            let Ok(f) = std::fs::OpenOptions::new()
                .write(true)
                .open(dir.path().join(file))
            else {
                return false;
            };
            match f.try_lock() {
                Ok(()) => false,
                Err(std::fs::TryLockError::WouldBlock) => true,
                Err(e) => panic!("lock probe failed: {e}"),
            }
        };
        m.start(spec).unwrap();
        wait_for(&m, "tree", |_| locked("leader") && locked("worker"));
        let expected = if shutdown {
            m.shutdown();
            JobState::Paused
        } else {
            m.cancel("tree").unwrap();
            JobState::Cancelled
        };
        wait_for(&m, "tree", |s| {
            s.record.state == expected && !locked("leader") && !locked("worker")
        });
    }

    #[test]
    fn cancel_kills_the_child_and_its_grandchild() {
        tree_stops(false);
    }

    #[test]
    fn shutdown_kills_the_child_and_its_grandchild() {
        tree_stops(true);
    }

    #[test]
    fn panel_only_copies_visible_lines_in_order() {
        let (manager, _) = manager();
        let record = JobRecord {
            spec: JobSpec::new("panel", "test", "Test", "unused", vec![]),
            state: JobState::Paused,
            started_ms: 10,
            ended_ms: Some(15),
            progress: Progress::default(),
            exit_code: None,
            error: None,
            runs: 1,
        };
        manager.insert_demo(record, vec!["early".into(), "middle".into(), "last".into()]);
        assert_eq!(
            manager.inspect("panel", |r| r.state),
            Some(JobState::Paused)
        );
        assert!(
            manager
                .snapshot_tail("panel", 0)
                .unwrap()
                .log_tail
                .is_empty()
        );
        assert_eq!(
            manager.snapshot_tail("panel", 2).unwrap().log_tail,
            ["middle", "last"]
        );
        assert_eq!(
            manager.snapshot("panel").unwrap().log_tail,
            ["early", "middle", "last"]
        );
    }

    #[test]
    fn a_damaged_log_prefix_does_not_hide_recent_progress_on_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("many.log");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&[0xff]).unwrap();
        file.write_all(&vec![b'x'; 500_000]).unwrap();
        for n in 0..LOG_TAIL_LINES + 3 {
            writeln!(file, "\n画像 {n}").unwrap();
        }
        drop(file);
        let log = read_log_tail(&path);
        assert_eq!(log.len(), LOG_TAIL_LINES);
        assert_eq!(log.front().unwrap(), "画像 3");
        assert_eq!(log.back().unwrap(), &format!("画像 {}", LOG_TAIL_LINES + 2));
    }

    #[test]
    fn cancel_then_quit_does_not_bring_the_job_back_as_paused() {
        let (mgr, tmp) = manager();
        let mut spec = JobSpec::new(
            "stop",
            "test",
            "Stop",
            std::env::current_exe().unwrap(),
            vec!["--exact".into(), CHILD_TEST.into()],
        );
        spec.env.push((
            "SUZAKU_JOB_TEST_DIR".into(),
            tmp.path().to_str().unwrap().into(),
        ));
        let stop = tmp.path().join("stop-file");
        spec.stop_file = Some(stop.clone());
        mgr.start_with_input(
            spec,
            "SUZAKU_TEST_SELECTION",
            &AtomicBool::new(false),
            |file| {
                file.write_all(b"a\nb\n").unwrap();
                Ok(())
            },
        )
        .unwrap();
        let live = wait_for(&mgr, "stop", |_| tmp.path().join("worker").exists());
        let input = live.record.spec.input_path(&mgr.inner.dir).unwrap();
        mgr.cancel("stop").unwrap();
        wait_for(&mgr, "stop", |_| stop.exists());
        mgr.shutdown();
        assert_eq!(
            mgr.snapshot("stop").unwrap().record.state,
            JobState::Cancelled
        );
        assert!(!input.exists());
    }

    #[cfg(unix)]
    #[test]
    fn pause_asks_through_the_stop_file_then_resume_continues() {
        let (m, d) = manager();
        let stop = d.path().join("stop");
        // Exits 143 once the stop file shows up (what the tagger does at a stage boundary); a resumed run just finishes.
        let loop_script = format!(
            "echo 'stage score'; while [ ! -e {s} ]; do sleep 0.05; done; echo stopping; exit 143",
            s = stop.display()
        );
        let mut spec = sh("t5", &loop_script);
        spec.stop_file = Some(stop.clone());
        spec.resume_args = Some(vec![
            "-c".into(),
            "echo 'stage write'; echo 'wd 3/3  1.0/s'".into(),
        ]);
        m.start(spec).unwrap();
        wait_for(&m, "t5", |s| s.record.progress.stage == "score");
        let first_start = m.snapshot("t5").unwrap().record.started_ms;
        m.pause("t5").unwrap();
        let s = wait_for(&m, "t5", |s| s.record.state == JobState::Paused);
        assert!(s.log_tail.iter().any(|l| l == "stopping"));
        assert!(
            !stop.exists(),
            "the stop file is removed once the child ended"
        );
        m.resume("t5").unwrap();
        let s = wait_for(&m, "t5", |s| s.record.state == JobState::Succeeded);
        assert_eq!(s.record.runs, 2);
        assert_eq!(
            s.record.started_ms, first_start,
            "the rollback window starts at the first start"
        );
        assert_eq!(s.record.progress.stage, "write");
        assert!(
            s.log_tail.iter().any(|l| l == "stopping"),
            "the log survives a resume"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_ignores_the_stop_file_is_terminated_after_the_grace_period() {
        let (m, d) = manager();
        let mut spec = sh(
            "t6",
            "trap '' TERM; echo ready; while true; do sleep 0.05; done",
        );
        spec.stop_file = Some(d.path().join("never-read"));
        spec.grace_secs = 1;
        m.start(spec).unwrap();
        wait_for(&m, "t6", |s| s.log_tail.iter().any(|l| l == "ready"));
        let t = Instant::now();
        m.pause("t6").unwrap();
        wait_for(&m, "t6", |s| s.record.state == JobState::Paused);
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "took {:?}",
            t.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_child_killed_from_outside_is_interrupted_and_resumable() {
        let (m, _d) = manager();
        let mut spec = sh("t7", "echo hi; kill -TERM $$; sleep 5");
        spec.resume_args = Some(vec!["-c".into(), "echo resumed".into()]);
        m.start(spec).unwrap();
        let s = wait_for(&m, "t7", |s| s.record.state == JobState::Interrupted);
        assert!(s.record.error.is_some());
        m.resume("t7").unwrap();
        wait_for(&m, "t7", |s| s.record.state == JobState::Succeeded);
    }

    #[cfg(unix)]
    #[test]
    fn a_job_that_cannot_resume_says_so() {
        let (m, _d) = manager();
        m.start(sh("t8", "exit 2")).unwrap();
        wait_for(&m, "t8", |s| s.record.state == JobState::Failed);
        assert!(m.resume("t8").unwrap_err().contains("cannot be resumed"));
        assert!(m.resume("nope").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_job_that_will_not_start_fails_cleanly() {
        let (m, _d) = manager();
        let spec = JobSpec::new("t9", "test", "Test", "/definitely/not/a/program", vec![]);
        assert!(m.start(spec).is_err());
        let s = m.snapshot("t9").unwrap();
        assert_eq!(s.record.state, JobState::Failed);
        assert!(s.record.error.unwrap().contains("Could not start"));
        // And the slot is free again.
        m.start(sh("t9", "echo ok")).unwrap();
        wait_for(&m, "t9", |s| s.record.state == JobState::Succeeded);
    }

    #[cfg(unix)]
    #[test]
    fn a_restart_finds_the_running_job_interrupted_and_resumes_it() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        {
            let m = JobManager::new(jobs.clone());
            let mut spec = sh(
                "t10",
                "echo 'stage score'; echo 'wd 40/100  2.0/s'; sleep 60",
            );
            spec.resume_args = Some(vec!["-c".into(), "echo 'stage write'; echo done".into()]);
            m.start(spec).unwrap();
            wait_for(&m, "t10", |s| s.record.progress.done == 40);
            // The app ends: shutdown stops the child and leaves a resumable record.
            m.shutdown();
        }
        let m2 = JobManager::new(jobs.clone());
        let s = m2.snapshot("t10").expect("the record survives the restart");
        assert!(
            matches!(s.record.state, JobState::Interrupted | JobState::Paused),
            "{:?}",
            s.record.state
        );
        assert_eq!(s.record.progress.stage, "score");
        assert!(
            s.log_tail.iter().any(|l| l.contains("wd 40/100")),
            "log tail is reloaded: {:?}",
            s.log_tail
        );
        m2.resume("t10").unwrap();
        let s = wait_for(&m2, "t10", |s| s.record.state == JobState::Succeeded);
        assert_eq!(s.record.runs, 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_record_left_running_by_a_crash_comes_back_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        let mut spec = sh("t11", "echo x");
        spec.resume_args = Some(vec![]);
        let record = JobRecord {
            spec,
            state: JobState::Running,
            started_ms: 1,
            ended_ms: None,
            progress: Progress {
                stage: "thumbs".into(),
                ..Progress::default()
            },
            exit_code: None,
            error: None,
            runs: 1,
        };
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(jobs.join("t11.json"), serde_json::to_vec(&record).unwrap()).unwrap();
        std::fs::write(jobs.join("t12.json"), b"{ not a record").unwrap();
        let m = JobManager::new(jobs.clone());
        let s = m.snapshot("t11").unwrap();
        assert_eq!(s.record.state, JobState::Interrupted);
        assert!(
            m.snapshot("t12").is_none(),
            "a damaged record is ignored, not fatal"
        );
        // The new state was written back.
        let again = JobManager::new(jobs);
        assert_eq!(
            again.snapshot("t11").unwrap().record.state,
            JobState::Interrupted
        );
    }

    #[cfg(unix)]
    #[test]
    fn dismiss_forgets_only_finished_jobs() {
        let (m, _d) = manager();
        m.start(sh("t13", "echo done")).unwrap();
        wait_for(&m, "t13", |s| s.record.state == JobState::Succeeded);
        m.dismiss("t13");
        assert!(m.snapshot("t13").is_none());
        m.start(sh("t13", "sleep 30")).unwrap();
        m.dismiss("t13");
        assert!(
            m.snapshot("t13").is_some(),
            "a running job is not dismissed"
        );
        m.cancel("t13").unwrap();
        wait_for(&m, "t13", |s| s.record.state == JobState::Cancelled);
    }

    #[test]
    fn the_waker_is_called_as_the_job_moves() {
        let (m, _d) = manager();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h = hits.clone();
        m.set_waker(Arc::new(move || {
            h.fetch_add(1, Ordering::SeqCst);
        }));
        m.start(JobSpec::new(
            "t14",
            "test",
            "Wake",
            std::env::current_exe().unwrap(),
            vec!["--exact".into(), CHILD_TEST.into()],
        ))
        .unwrap();
        wait_for(&m, "t14", |s| {
            s.record.state == JobState::Succeeded && hits.load(Ordering::SeqCst) >= 2
        });
        assert!(m.revision() > 1);
    }
}
