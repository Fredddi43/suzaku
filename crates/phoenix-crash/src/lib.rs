//! Opt-in crash reports for Suzaku Desktop and the background server.
//!
//! Nothing is recorded or sent unless both are true:
//!
//! 1. The build has a Sentry address, taken from `SUZAKU_SENTRY_DSN` at compile time. Without it
//!    [`install`] does nothing: no panic hook, no thread, no file.
//! 2. The person switched **Settings → General → Crash Reports** on. The choice is a file of its
//!    own, [`CONSENT_FILE`] in the per-user directory, which both programs read at every crash
//!    and again before every send. It is not a field of `desktop_settings.json`: that file is
//!    rewritten whole, so a stale copy could switch reports back on, and its saves can be
//!    blocked, so switching off could fail.
//!
//! A report is written to `<user dir>/crash-reports/` first and sent from a background thread, or
//! at the next start when the crash ended the program. A sent one stays for a day so that a
//! program crashing at every start does not report the same place each time. Switching reports
//! off deletes them all. [`report`] says what a report holds. Only Rust panics are covered, not
//! a crash inside a native library.

mod dsn;
pub mod report;

use std::cell::Cell;
use std::collections::HashSet;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub use dsn::Dsn;
pub use report::{Component, Report};

/// Holds [`CONSENT_YES`] while reports are switched on, in the per-user directory.
pub const CONSENT_FILE: &str = "crash-reports.on";
const CONSENT_YES: &[u8] = b"on\n";
/// Folder of the reports, inside the per-user directory.
pub const REPORTS_DIR: &str = "crash-reports";

/// Different crashes reported per run: a loop that panics must not flood anybody.
const MAX_PER_RUN: usize = 10;
const MAX_PENDING: usize = 20;
/// Reports that could not be sent for this long are dropped.
const MAX_AGE_SECS: u64 = 30 * 24 * 60 * 60;
/// How long a sent report keeps the same crash from being reported again.
const REPEAT_SECS: u64 = 24 * 60 * 60;
const FIRST_RETRY: Duration = Duration::from_secs(5 * 60);
const LAST_RETRY: Duration = Duration::from_secs(6 * 60 * 60);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

static REPORTER: OnceLock<Arc<Reporter>> = OnceLock::new();

/// Where reports go, and where the person's choice and the reports are kept.
#[derive(Debug, Clone)]
pub struct Config {
    pub component: Component,
    pub dsn: Dsn,
    /// The per-user directory.
    pub user_dir: PathBuf,
}

/// The address compiled into this build, if there is a valid one.
fn built_in_dsn() -> Option<Dsn> {
    option_env!("SUZAKU_SENTRY_DSN").and_then(Dsn::parse)
}

/// Whether this build can send crash reports at all.
pub fn available() -> bool {
    built_in_dsn().is_some()
}

/// Starts crash reporting for this process if the build has an address. Call once, early.
pub fn install(component: Component, user_dir: Option<PathBuf>) {
    let (Some(dsn), Some(user_dir)) = (built_in_dsn(), user_dir) else {
        return;
    };
    install_with(Config {
        component,
        dsn,
        user_dir,
    });
}

/// [`install`] with an explicit configuration. Only the first call in a process counts.
pub fn install_with(config: Config) {
    let (wake, woken) = channel();
    let reporter = Arc::new(Reporter {
        config,
        reported: AtomicUsize::new(0),
        seen: Mutex::new(HashSet::new()),
        wake,
    });
    if REPORTER.set(Arc::clone(&reporter)).is_err() {
        return;
    }
    let sender = Arc::clone(&reporter);
    let _ = std::thread::Builder::new()
        .name("suzaku-crash-reports".into())
        .spawn(move || sender.send_loop(&woken));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        reporter.capture(info);
    }));
}

/// The person's saved choice. `None` when it cannot be read, which allows nothing either.
fn saved_choice(user_dir: &Path) -> Option<bool> {
    match std::fs::read(user_dir.join(CONSENT_FILE)) {
        Ok(content) => Some(content == CONSENT_YES),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Whether the person switched crash reports on.
pub fn consent(user_dir: &Path) -> bool {
    saved_choice(user_dir) == Some(true)
}

/// Saves the person's choice, for every Suzaku program at once. `false` also deletes all reports.
/// After an error [`consent`] tells what holds; a failed `true` never leaves a yes behind if the
/// file can still be removed.
pub fn set_consent(user_dir: &Path, on: bool) -> std::io::Result<()> {
    let file = user_dir.join(CONSENT_FILE);
    if on {
        let mut options = phoenix_core::atomic_fs::WriteOptions::DURABLE.private();
        options.create_parent = true;
        return phoenix_core::atomic_fs::write(&file, CONSENT_YES, options).inspect_err(|_| {
            let _ = std::fs::remove_file(&file);
        });
    }
    let removed = match std::fs::remove_file(&file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            // A file that cannot be removed may still take other content.
            std::fs::write(&file, b"").map_err(|_| error)
        }
        _ => Ok(()),
    };
    delete_reports(&user_dir.join(REPORTS_DIR));
    removed
}

struct Reporter {
    config: Config,
    reported: AtomicUsize,
    /// Source locations already reported in this run.
    seen: Mutex<HashSet<(String, u32)>>,
    wake: Sender<()>,
}

thread_local! {
    static CAPTURING: Cell<bool> = const { Cell::new(false) };
}

impl Reporter {
    fn choice(&self) -> Option<bool> {
        saved_choice(&self.config.user_dir)
    }

    fn reports_dir(&self) -> PathBuf {
        self.config.user_dir.join(REPORTS_DIR)
    }

    /// Runs inside the panic hook, where another panic would abort: no unwrap, no waiting lock.
    fn capture(&self, info: &PanicHookInfo<'_>) {
        if CAPTURING.try_with(|c| c.replace(true)).unwrap_or(true) {
            return;
        }
        self.capture_once(info);
        let _ = CAPTURING.try_with(|c| c.set(false));
    }

    fn capture_once(&self, info: &PanicHookInfo<'_>) {
        if self.choice() != Some(true) {
            return;
        }
        if let Some(at) = info.location() {
            let Ok(mut seen) = self.seen.try_lock() else {
                return;
            };
            if !seen.insert((at.file().to_string(), at.line())) {
                return;
            }
        }
        // Another crash is also an occasion to retry what is waiting.
        let _ = self.wake.send(());
        let dir = self.reports_dir();
        if self.reported.fetch_add(1, Ordering::Relaxed) >= MAX_PER_RUN
            || report_files(&dir, PENDING).len() >= MAX_PENDING
        {
            return;
        }
        let backtrace = std::backtrace::Backtrace::force_capture().to_string();
        let Some(report) = Report::from_panic(self.config.component, info, &backtrace) else {
            return;
        };
        let known = [PENDING, SENT]
            .iter()
            .flat_map(|kind| report_files(&dir, kind))
            .filter_map(|path| read_report(&path))
            .any(|earlier| earlier.same_crash(&report));
        if known {
            return;
        }
        let Ok(json) = serde_json::to_vec(&report) else {
            return;
        };
        let mut options = phoenix_core::atomic_fs::WriteOptions::FILE_SYNCED.private();
        options.create_parent = true;
        let path = dir.join(format!("{}.{PENDING}", report.id));
        if phoenix_core::atomic_fs::write(&path, &json, options).is_ok() {
            // Switched off while this was being written.
            if self.choice() == Some(false) {
                delete_reports(&dir);
                return;
            }
            let _ = self.wake.send(());
        }
    }

    /// Sends what an earlier run left behind, then each new report as it is written. What could
    /// not be sent (no network yet after a start at boot) is tried again, less and less often.
    fn send_loop(&self, woken: &Receiver<()>) {
        let mut done = HashSet::new();
        let mut wait = FIRST_RETRY;
        loop {
            let waiting = self.send_pending(&mut done);
            let next = if waiting {
                woken.recv_timeout(wait)
            } else {
                wait = FIRST_RETRY;
                woken.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match next {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => wait = (wait * 2).min(LAST_RETRY),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// `true` while reports are left to send. `done` holds the ids sent in this run, for a file
    /// that could not be marked as sent.
    fn send_pending(&self, done: &mut HashSet<String>) -> bool {
        let dir = self.reports_dir();
        for path in report_files(&dir, SENT) {
            if read_report(&path).is_none_or(|report| report.older_than(REPEAT_SECS)) {
                let _ = std::fs::remove_file(path);
            }
        }
        if self.choice() == Some(false) {
            delete_reports(&dir);
            return false;
        }
        let files = report_files(&dir, PENDING);
        if files.is_empty() {
            return false;
        }
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return true;
        };
        let https = self.config.dsn.https;
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("suzaku/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .https_only(https)
            .timeout(SEND_TIMEOUT);
        if !https {
            // This machine: never through a proxy.
            builder = builder.no_proxy();
        }
        let Ok(client) = builder.build() else {
            return true;
        };
        let mut waiting = false;
        for path in files {
            let report = read_report(&path).filter(|report| !report.older_than(MAX_AGE_SECS));
            let Some(report) = report else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            if !done.contains(&report.id) {
                match self.choice() {
                    Some(true) => {}
                    Some(false) => {
                        delete_reports(&dir);
                        return false;
                    }
                    None => return true,
                }
                match runtime.block_on(deliver(&client, &self.config.dsn, &report)) {
                    Delivery::Done => {}
                    Delivery::Refused => {
                        waiting = true;
                        continue;
                    }
                    Delivery::Unreachable => return true,
                }
                done.insert(report.id);
            }
            if std::fs::rename(&path, path.with_extension(SENT)).is_err() {
                let _ = std::fs::remove_file(&path);
            }
        }
        // Switched off while sending.
        if self.choice() == Some(false) {
            delete_reports(&dir);
            return false;
        }
        waiting
    }
}

enum Delivery {
    /// Accepted, or refused in a way a retry cannot change.
    Done,
    /// The server failed on this report; another one may pass.
    Refused,
    /// No connection, or the server asks to slow down.
    Unreachable,
}

async fn deliver(client: &reqwest::Client, dsn: &Dsn, report: &Report) -> Delivery {
    let auth = format!(
        "Sentry sentry_version=7, sentry_client=suzaku/{}, sentry_key={}",
        env!("CARGO_PKG_VERSION"),
        dsn.key
    );
    let sent = client
        .post(&dsn.endpoint)
        .header("content-type", "application/x-sentry-envelope")
        .header("x-sentry-auth", auth)
        .body(report.envelope())
        .send()
        .await;
    let Ok(response) = sent else {
        return Delivery::Unreachable;
    };
    match response.status() {
        reqwest::StatusCode::TOO_MANY_REQUESTS => Delivery::Unreachable,
        reqwest::StatusCode::REQUEST_TIMEOUT => Delivery::Refused,
        status if status.is_server_error() => Delivery::Refused,
        _ => Delivery::Done,
    }
}

/// File extensions of the reports.
const PENDING: &str = "json";
const SENT: &str = "sent";

fn read_report(path: &Path) -> Option<Report> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The reports of one kind in `dir`: files named `<32 hex digits>.<kind>`, nothing else.
fn report_files(dir: &Path, kind: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|extension| extension == kind)
                && path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .collect()
}

fn delete_reports(dir: &Path) {
    let mut files = report_files(dir, PENDING);
    files.extend(report_files(dir, SENT));
    // Writes that a crash cut short.
    files.extend(
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(phoenix_core::atomic_fs::is_temp_name)
            })
            .map(|entry| entry.path()),
    );
    for path in files {
        let _ = std::fs::remove_file(path);
    }
    // Only goes when empty.
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_is_no_until_saved_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("suzaku");
        assert!(!consent(&user), "no folder");
        set_consent(&user, false).unwrap();
        assert!(!user.exists(), "a no writes nothing");
        set_consent(&user, true).unwrap();
        assert!(consent(&user));
        set_consent(&user, false).unwrap();
        assert!(!consent(&user));
        for other in ["", "on", "off\n", "true"] {
            std::fs::write(user.join(CONSENT_FILE), other).unwrap();
            assert!(!consent(&user), "{other:?}");
        }
        // Unreadable is not a yes, and not a no that would delete reports.
        std::fs::remove_file(user.join(CONSENT_FILE)).unwrap();
        std::fs::create_dir(user.join(CONSENT_FILE)).unwrap();
        assert!(!consent(&user));
        assert_eq!(saved_choice(&user), None);
        assert!(set_consent(&user, true).is_err());
        assert!(!consent(&user));
    }

    #[test]
    fn switching_off_deletes_every_report_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        set_consent(dir.path(), true).unwrap();
        let reports = dir.path().join(REPORTS_DIR);
        std::fs::create_dir(&reports).unwrap();
        let id = "a".repeat(32);
        for name in [
            format!("{id}.json"),
            format!("{id}.sent"),
            "notes.json".into(),
        ] {
            std::fs::write(reports.join(name), "{}").unwrap();
        }
        set_consent(dir.path(), false).unwrap();
        let left: Vec<_> = std::fs::read_dir(&reports)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["notes.json"]);
    }

    #[test]
    fn a_build_without_an_address_stays_inert() {
        if available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        set_consent(dir.path(), true).unwrap();
        install(Component::Desktop, Some(dir.path().to_path_buf()));
        assert!(REPORTER.get().is_none());
        assert!(!dir.path().join(REPORTS_DIR).exists());
    }
}
