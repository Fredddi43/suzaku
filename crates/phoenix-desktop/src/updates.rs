//! Desktop update checks run off-thread. Only a normal quit consumes a verified update.
//! Closing a window to the tray keeps the installed programs untouched.

#[cfg(target_os = "linux")]
mod appimage;
mod feed;
mod install;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rune::{El, Tx, row, text};
use tokio::sync::watch;

use crate::assets;
use crate::settings::{card, primary_button, setting_row, small_button, toggle_switch};
use crate::state::{DesktopState, JobSlot};
use crate::theme::{PhoenixTheme, TYPE_SUBHEAD};
use feed::{DownloadProgress, ProgressReporter};
use install::Pending;

const VERSION: &str = env!("CARGO_PKG_VERSION");
// Source builds and package managers own their binaries. Only GitHub release builds self-install.
const OFFICIAL: bool = match option_env!("SUZAKU_OFFICIAL_DESKTOP_BUILD") {
    Some(value) => matches!(value.as_bytes(), b"1"),
    None => false,
};
const RELEASES: &str = "https://github.com/Fredddi43/suzaku/releases/latest";
const INSTALL_FAILED: &str = "The last update could not be installed. Close other copies of Suzaku or download the release manually.";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
static ON_QUIT: Mutex<Option<Pending>> = Mutex::new(None);

/// Package-managed builds can still check for releases manually.
fn self_updates() -> bool {
    #[cfg(any(target_os = "linux", windows))]
    {
        static MANAGED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        OFFICIAL
            && !MANAGED
                .get_or_init(|| std::env::current_exe().map_or(true, |exe| managed_program(&exe)))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        OFFICIAL
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn managed_program(exe: &std::path::Path) -> bool {
    exe == std::path::Path::new("/usr/bin/suzaku") || exe == std::path::Path::new("/app/bin/suzaku")
}

#[cfg(windows)]
fn managed_program(exe: &std::path::Path) -> bool {
    crate::MICROSOFT_STORE || exe.parent().is_some_and(scoop_install)
}

/// Scoop extracts the same ZIP as a portable install. Its two receipts live
/// next to the executables, including in custom roots and global installs.
#[cfg(any(windows, test))]
fn scoop_install(folder: &std::path::Path) -> bool {
    ["scoop-", ""].iter().any(|prefix| {
        folder.join(format!("{prefix}manifest.json")).is_file()
            && folder.join(format!("{prefix}install.json")).is_file()
    })
}

pub fn default_enabled() -> bool {
    #[cfg(windows)]
    if OFFICIAL && !crate::MICROSOFT_STORE && !cfg!(test) {
        return install::default_updates();
    }
    true
}

#[derive(Default, Clone)]
pub struct Updates {
    active: bool,
    due: Option<Instant>,
    status: Status,
    progress: Option<(u64, u64)>,
    job: Option<Job>,
}

impl Updates {
    /// Returns the staged release version when a verified update is waiting to install on quit.
    pub fn ready_version(&self) -> Option<&str> {
        match &self.status {
            Status::Ready(version) => Some(version.as_str()),
            _ => None,
        }
    }
}

#[derive(Default, Clone, PartialEq, Eq, Debug)]
enum Status {
    #[default]
    Idle,
    Checking,
    Automatic,
    Downloading,
    Current,
    Available(String),
    Ready(String),
    Error(&'static str),
}

#[derive(Clone)]
struct Job {
    result: JobSlot<Result<Outcome, &'static str>>,
    cancel: watch::Sender<bool>,
    progress: Arc<DownloadProgress>,
}

enum Outcome {
    Current,
    Available(String),
    Ready(Pending),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Task {
    Automatic,
    Check,
    Download,
}

fn remaining(last: i64, now: i64) -> Duration {
    if last <= 0 || last > now {
        Duration::ZERO
    } else {
        DAY.saturating_sub(Duration::from_secs((now - last) as u64))
    }
}

fn check_startup_failure(state: &mut DesktopState, root: &std::path::Path, installer_failed: bool) {
    let flag = root.join("desktop-update-failed");
    if flag.is_file() || installer_failed {
        state.updates.status = Status::Error(INSTALL_FAILED);
        let _ = std::fs::remove_file(flag);
        state.show_launch_notice(INSTALL_FAILED.to_owned());
    }
}

#[cfg(not(test))]
pub fn setup(state: &mut DesktopState) {
    if crate::MICROSOFT_STORE {
        return;
    }
    state.updates.active = self_updates();
    if state.updates.active && state.prefs.automatic_updates {
        let wait = remaining(
            state.prefs.last_update_check,
            chrono::Utc::now().timestamp(),
        );
        // Give launch and library migration priority. Users can also opt out on first launch.
        state.updates.due = Some(Instant::now() + wait.max(Duration::from_secs(30)));
    }
    if let Some(root) = crate::library::LiveLibrary::user_dir() {
        let installer_failed = state.updates.active && install::cleanup(&root.join("updates"));
        check_startup_failure(state, &root, installer_failed);
    }
}

async fn check(task: Task, progress: &mut ProgressReporter) -> Result<Outcome, &'static str> {
    let client = feed::client()?;
    let bytes = feed::latest(&client).await?;
    let Some(manifest) = feed::verify(&bytes)? else {
        return Ok(Outcome::Current);
    };
    if !self_updates() || task == Task::Check {
        return Ok(Outcome::Available(manifest.version));
    }
    let pending = Pending::new(&manifest)?;
    feed::download(&client, &manifest, &pending.name, &pending.path(), progress).await?;
    Ok(Outcome::Ready(pending))
}

async fn run(
    task: Task,
    mut cancel: watch::Receiver<bool>,
    mut progress: ProgressReporter,
) -> Result<Outcome, &'static str> {
    // Dropping the fetch future interrupts connection setup and stalled downloads too.
    tokio::select! {
        biased;
        _ = cancel.changed() => Err("Update cancelled."),
        response = check(task, &mut progress) => response,
    }
}

fn start(state: &mut DesktopState, task: Task) {
    if state.updates.job.is_some() || matches!(state.updates.status, Status::Ready(_)) {
        return;
    }
    let result = Arc::new(Mutex::new(None));
    let progress = Arc::new(DownloadProgress::default());
    let (cancel, receiver) = watch::channel(false);
    let job = Job {
        result: result.clone(),
        cancel,
        progress: progress.clone(),
    };
    let waker = state.waker.clone();
    let reporter = ProgressReporter::new(progress, waker.clone());
    let spawned = std::thread::Builder::new()
        .name("suzaku-update".into())
        .spawn(move || {
            let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "Could not start the update check.")?
                    .block_on(run(task, receiver, reporter))
            }))
            .unwrap_or(Err("Update check interrupted."));
            *result.lock().unwrap_or_else(|p| p.into_inner()) = Some(response);
            if let Some(wake) = waker {
                wake();
            }
        });
    state.updates.due = Some(Instant::now() + DAY);
    if spawned.is_err() {
        state.updates.status = Status::Error("Could not start the update check.");
        return;
    }
    // Persist the attempt so an offline machine does not contact GitHub on every relaunch.
    state.prefs.last_update_check = chrono::Utc::now().timestamp();
    state.save_prefs();
    state.updates.progress = None;
    state.updates.status = match task {
        Task::Check => Status::Checking,
        Task::Automatic => Status::Automatic,
        Task::Download => Status::Downloading,
    };
    state.updates.job = Some(job);
}

fn cancel(state: &mut DesktopState) {
    if let Some(job) = state.updates.job.take() {
        let _ = job.cancel.send(true);
    }
    if let Status::Ready(version) = &state.updates.status {
        ON_QUIT.lock().unwrap_or_else(|p| p.into_inner()).take();
        let notice = format!("Suzaku {version} will install when you quit.");
        state.lock.pending_notices.retain(|n| n != &notice);
        if state.status_toast.as_ref() == Some(&notice) {
            state.dismiss_status_toast();
        }
        if let Some(preparing) = state.library_preparing.as_mut()
            && preparing.notice.as_ref() == Some(&notice)
        {
            preparing.notice = None;
        }
    }
    state.updates.progress = None;
    state.updates.status = Status::Idle;
    state.sync_tray_menu();
}

fn quit_and_install(state: &mut DesktopState, tx: &mut Tx) {
    state.flush_dirty_boards_save();
    phoenix_ai::llama_runtime::kill_all_servers();
    crate::plugin_jobs::global().shutdown();
    tx.quit();
}

fn toggle(state: &mut DesktopState) {
    let enabled = !state.prefs.automatic_updates;
    state.prefs.automatic_updates = enabled;
    if !enabled {
        cancel(state);
        state.updates.due = None;
    } else {
        state.updates.due = Some(Instant::now());
    }
    if !cfg!(test) && !state.prefs.save() {
        state.status_toast = Some(
            "This update preference applies only until you quit. Settings could not be saved."
                .into(),
        );
    }
}

pub fn poll(state: &mut DesktopState, tx: &mut Tx) -> bool {
    let mut changed = false;
    if let Some(job) = &state.updates.job {
        let snapshot = job.progress.snapshot();
        if snapshot != state.updates.progress {
            state.updates.progress = snapshot;
            changed = true;
        }
        let result = job.result.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(outcome) = result {
            state.updates.job = None;
            state.updates.progress = None;
            state.updates.status = match outcome {
                Ok(Outcome::Current) => Status::Current,
                Ok(Outcome::Available(version)) => Status::Available(version),
                Ok(Outcome::Ready(update)) => {
                    let version = update.version.clone();
                    *ON_QUIT.lock().unwrap_or_else(|p| p.into_inner()) = Some(update);
                    state.show_launch_notice(format!(
                        "Suzaku {version} will install when you quit."
                    ));
                    Status::Ready(version)
                }
                Err(reason) => Status::Error(reason),
            };
            changed = true;
        }
    }
    if state.updates.active
        && state.prefs.automatic_updates
        && state.updates.job.is_none()
        && !matches!(state.updates.status, Status::Ready(_))
        && let Some(due) = state.updates.due
    {
        if Instant::now() >= due {
            start(state, Task::Automatic);
            changed = true;
        }
        if let Some(next) = state.updates.due {
            tx.wake_after(next.saturating_duration_since(Instant::now()));
        }
    }
    changed
}

/// Called from the final quit hook, before releasing the single-instance lock.
pub fn install_on_exit() {
    let pending = ON_QUIT.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(update) = pending
        && let Err(error) = update.install()
    {
        eprintln!("Desktop update failed: {error}");
        if let Some(dir) = crate::library::LiveLibrary::user_dir() {
            let _ = std::fs::File::create_new(dir.join("desktop-update-failed"));
        }
    }
}

fn format_download_progress(downloaded: u64, total: u64) -> String {
    let clamped = downloaded.min(total);
    let pct = clamped.saturating_mul(100).checked_div(total).unwrap_or(0);
    let done_mb = clamped as f64 / 1_000_000.0;
    let total_mb = total as f64 / 1_000_000.0;
    format!("Downloading update… {done_mb:.1} / {total_mb:.1} MB ({pct}%)")
}

pub fn settings(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut section = card(theme).key("settings-updates").child(
        text("Software updates")
            .font(TYPE_SUBHEAD)
            .color(theme.text_primary),
    );
    if crate::MICROSOFT_STORE {
        return section.child(
            text(format!(
                "Suzaku {VERSION} · Microsoft Store manages updates."
            ))
            .color(theme.text_secondary)
            .wrap(),
        );
    }
    if self_updates() || cfg!(test) {
        section = section.child(setting_row(
            "Automatic updates",
            "Check GitHub daily and install verified updates when you quit. Closing to the tray keeps Suzaku running.",
            toggle_switch("set-auto-update", "Automatic updates", state.prefs.automatic_updates, theme, toggle),
            theme,
        ));
    }
    let current = format!("Suzaku {VERSION}");
    let status = match &state.updates.status {
        Status::Idle if !self_updates() => {
            "This build is managed outside Suzaku. You can still check for releases.".to_owned()
        }
        Status::Idle => "Check for the latest stable version on GitHub.".to_owned(),
        Status::Current => "You’re up to date.".to_owned(),
        Status::Checking => "Checking GitHub for updates…".to_owned(),
        Status::Automatic => match state.updates.progress {
            Some((downloaded, total)) => format_download_progress(downloaded, total),
            None => "Checking GitHub and downloading any available update…".to_owned(),
        },
        Status::Downloading => match state.updates.progress {
            Some((downloaded, total)) => format_download_progress(downloaded, total),
            None => "Downloading and verifying the update…".to_owned(),
        },
        Status::Available(v) => format!("Suzaku {v} is available."),
        Status::Ready(v) => format!("Suzaku {v} is verified and ready. Quit to install it."),
        Status::Error(message) => (*message).to_owned(),
    };
    let button = match state.updates.status {
        Status::Ready(_) => primary_button(
            "set-quit-install-update",
            "Quit & Install",
            &assets::REFRESH,
            theme,
        )
        .on_press_tx(quit_and_install),
        Status::Checking | Status::Automatic | Status::Downloading => {
            small_button("set-cancel-update", "Cancel update", &assets::X_MARK, theme)
                .on_press(cancel)
        }
        Status::Available(_) if self_updates() => small_button(
            "set-download-update",
            "Download update",
            &assets::FOLDER_DOWNLOAD,
            theme,
        )
        .on_press(|s: &mut DesktopState| start(s, Task::Download)),
        _ => small_button(
            "set-check-update",
            "Check for updates",
            &assets::REFRESH,
            theme,
        )
        .on_press(|s: &mut DesktopState| start(s, Task::Check)),
    };
    section = section.child(setting_row(&current, &status, button, theme));
    if matches!(
        state.updates.status,
        Status::Available(_) | Status::Ready(_) | Status::Error(_)
    ) {
        let mut actions = row().gap(8.0);
        if matches!(state.updates.status, Status::Ready(_)) {
            actions = actions.child(
                small_button("set-cancel-update", "Cancel update", &assets::X_MARK, theme)
                    .on_press(cancel),
            );
        }
        actions = actions.child(
            small_button(
                "set-open-release",
                "View release notes",
                &assets::EXTERNAL_LINK,
                theme,
            )
            .on_press_tx(|s: &mut DesktopState, tx: &mut Tx| {
                if tx.open_url(RELEASES).is_err() {
                    s.status_toast = Some("Could not open GitHub Releases.".into());
                }
            }),
        );
        section = section.child(actions);
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DesktopPreferences;

    #[cfg(all(windows, feature = "microsoft-store"))]
    #[test]
    fn store_install_never_self_updates() {
        assert!(!self_updates());
        assert!(managed_program(std::path::Path::new(
            r"C:\Apps\Suzaku\suzaku.exe"
        )));
    }

    #[test]
    fn scoop_receipts_distinguish_managed_installs_from_portable_copies() {
        for prefix in ["scoop-", ""] {
            let root = tempfile::tempdir().unwrap();
            let folder = root.path();
            assert!(!scoop_install(folder));
            std::fs::write(folder.join(format!("{prefix}manifest.json")), "{}").unwrap();
            assert!(!scoop_install(folder));
            std::fs::write(folder.join(format!("{prefix}install.json")), "{}").unwrap();
            assert!(scoop_install(folder));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn system_packages_defer_to_their_manager_but_portable_copies_can_update() {
        for path in ["/usr/bin/suzaku", "/app/bin/suzaku"] {
            assert!(managed_program(std::path::Path::new(path)));
        }
        for path in ["/home/me/bin/suzaku", "/tmp/.mount_Suzaku/usr/bin/suzaku"] {
            assert!(!managed_program(std::path::Path::new(path)));
        }
    }

    #[test]
    fn checks_once_a_day_and_handles_clock_changes() {
        assert!(remaining(0, 100).is_zero());
        assert!(remaining(500, 100).is_zero());
        assert_eq!(remaining(100, 101), DAY - Duration::from_secs(1));
        assert!(remaining(100, 86500).is_zero());
    }

    #[test]
    fn first_library_open_and_later_switches_preserve_the_schedule_and_inflight_check() {
        let mut state = DesktopState::default();
        let due = Instant::now() + DAY;
        state.updates.active = true;
        state.updates.due = Some(due);
        let (first, first_dir) = crate::library::tests::seeded_library("updates-first");
        let boot = first.bootstrap().unwrap();
        state.install_library(Arc::new(first), boot);
        assert!(state.updates.active);
        assert_eq!(state.updates.due, Some(due));

        let (cancel, _receiver) = watch::channel(false);
        let result = Arc::new(Mutex::new(None));
        state.updates.status = Status::Checking;
        state.updates.job = Some(Job {
            result: result.clone(),
            cancel,
            progress: Arc::new(DownloadProgress::default()),
        });
        let (next, next_dir) = crate::library::tests::seeded_library("updates-next");
        let boot = next.bootstrap().unwrap();
        state.install_library(Arc::new(next), boot);
        assert_eq!(state.updates.status, Status::Checking);
        *result.lock().unwrap() = Some(Ok(Outcome::Current));
        assert!(poll(&mut state, &mut Tx::default()));
        assert_eq!(state.updates.status, Status::Current);
        assert_eq!(state.updates.due, Some(due));
        drop(state);
        let _ = std::fs::remove_dir_all(first_dir);
        let _ = std::fs::remove_dir_all(next_dir);
    }

    #[tokio::test]
    async fn updates_default_on_and_disabling_cancels_pending_work() {
        let mut state = DesktopState::default();
        let old: DesktopPreferences = serde_json::from_str("{}").unwrap();
        assert!(old.automatic_updates && state.prefs.automatic_updates);
        let (cancel, receiver) = watch::channel(false);
        let progress = Arc::new(DownloadProgress::default());
        state.updates.job = Some(Job {
            result: Arc::new(Mutex::new(Some(Ok(Outcome::Current)))),
            cancel,
            progress: progress.clone(),
        });
        state.updates.active = true;
        state.updates.due = Some(Instant::now());
        toggle(&mut state);
        assert!(*receiver.borrow());
        assert!(matches!(
            run(
                Task::Automatic,
                receiver,
                ProgressReporter::new(progress, None)
            )
            .await,
            Err("Update cancelled.")
        ));
        assert!(!poll(&mut state, &mut Tx::default()));
        assert!(state.updates.job.is_none() && state.updates.due.is_none());
        let saved: DesktopPreferences =
            serde_json::from_str(&serde_json::to_string(&state.prefs).unwrap()).unwrap();
        assert!(!saved.automatic_updates);
    }

    #[test]
    fn startup_failure_marker_deletes_flag_and_surfaces_launch_notice() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("desktop-update-failed");

        // Unlocked launch surfaces the error toast immediately.
        std::fs::write(&flag, b"").unwrap();
        let mut unlocked = DesktopState::default();
        check_startup_failure(&mut unlocked, dir.path(), false);
        assert!(!flag.exists());
        assert_eq!(unlocked.updates.status, Status::Error(INSTALL_FAILED));
        assert_eq!(unlocked.status_toast.as_deref(), Some(INSTALL_FAILED));

        // Locked launch queues behind an earlier prefs_lenient notice without clobbering it.
        std::fs::write(&flag, b"").unwrap();
        let mut locked = DesktopState::default();
        locked.lock.locked = true;
        locked.show_launch_notice("Settings file could not be read".to_owned());
        check_startup_failure(&mut locked, dir.path(), false);
        assert!(!flag.exists());
        assert_eq!(locked.updates.status, Status::Error(INSTALL_FAILED));
        assert!(locked.status_toast.is_none());
        let queued: Vec<&str> = locked
            .lock
            .pending_notices
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            queued,
            vec!["Settings file could not be read", INSTALL_FAILED]
        );
    }

    #[test]
    fn ready_outcome_while_locked_queues_notice_and_updates_menus_after_unlock() {
        let mut state = DesktopState::default();
        // Exercise notice delivery without configuring a credential.
        state.lock.locked = true;

        let (cancel_tx, _rx) = watch::channel(false);
        state.updates.job = Some(Job {
            result: Arc::new(Mutex::new(Some(Ok(Outcome::Ready(Pending::test_ready(
                "0.10.0",
            )))))),
            cancel: cancel_tx,
            progress: Arc::new(DownloadProgress::default()),
        });
        assert!(poll(&mut state, &mut Tx::default()));
        assert_eq!(state.updates.ready_version(), Some("0.10.0"));
        assert!(
            state.status_toast.is_none(),
            "toast stays hidden while locked"
        );
        assert_eq!(
            state.lock.pending_notices.front().map(String::as_str),
            Some("Suzaku 0.10.0 will install when you quit.")
        );
        // Menus must not expose staged update details while locked.
        assert_eq!(state.tray_ready_update(), None);
        let locked_footer = crate::app_menu::footer_entries(&state);
        assert!(matches!(
            locked_footer.last(),
            Some(crate::app_menu::MenuEntry::Item { label, .. }) if label == "Quit"
        ));

        // Unlocking replays the queued ready toast and exposes Quit & Install in menus.
        state.submit_unlock();
        assert!(!state.is_locked());
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Suzaku 0.10.0 will install when you quit.")
        );
        assert_eq!(state.tray_ready_update(), Some("0.10.0"));
        let unlocked_footer = crate::app_menu::footer_entries(&state);
        assert!(matches!(
            unlocked_footer.last(),
            Some(crate::app_menu::MenuEntry::Item { label, .. })
                if label == "Quit & Install Suzaku 0.10.0"
        ));

        // Cancelling reverts the menu back to standard Quit.
        cancel(&mut state);
        assert!(state.status_toast.is_none());
        assert_eq!(state.tray_ready_update(), None);
        let reverted_footer = crate::app_menu::footer_entries(&state);
        assert!(matches!(
            reverted_footer.last(),
            Some(crate::app_menu::MenuEntry::Item { label, .. }) if label == "Quit"
        ));
    }

    #[cfg(not(all(windows, feature = "microsoft-store")))]
    #[test]
    fn settings_renders_ready_actions_and_live_download_progress() {
        let mut state = DesktopState::default();
        let progress = Arc::new(DownloadProgress::default());
        let (cancel_tx, _rx) = watch::channel(false);
        state.updates.status = Status::Downloading;
        state.updates.job = Some(Job {
            result: Arc::new(Mutex::new(None)),
            cancel: cancel_tx,
            progress: progress.clone(),
        });

        let mut reporter = ProgressReporter::new(progress, None);
        let t0 = Instant::now();
        reporter.start_at(100_000_000, t0);
        reporter.advance_at(25_000_000, 100_000_000, t0 + Duration::from_millis(300));
        assert!(poll(&mut state, &mut Tx::default()));
        assert_eq!(state.updates.progress, Some((25_000_000, 100_000_000)));
        assert_eq!(
            format_download_progress(25_000_000, 100_000_000),
            "Downloading update… 25.0 / 100.0 MB (25%)"
        );

        // Both Status::Downloading and Status::Automatic render live MB and percentage.
        for status in [Status::Downloading, Status::Automatic] {
            state.updates.status = status;
            let mut rt = rune::Runtime::new(
                state.clone(),
                |s: &DesktopState, _cx| {
                    let theme = PhoenixTheme::from_state(s);
                    settings(s, &theme)
                },
                (720.0, 480.0),
                rune::Env::new(true, 1.0),
            );
            rt.frame(0.0);
            assert!(rt.elements().into_iter().any(|e| {
                e.text.as_deref() == Some("Downloading update… 25.0 / 100.0 MB (25%)")
            }));
        }

        // Render Settings for Status::Ready and verify all three action buttons mount,
        // and clicking Cancel update clears the staged update.
        state.updates.job = None;
        state.updates.progress = None;
        state.updates.status = Status::Ready("0.10.0".to_owned());
        let mut rt = rune::Runtime::new(
            state,
            |s: &DesktopState, _cx| {
                let theme = PhoenixTheme::from_state(s);
                settings(s, &theme)
            },
            (720.0, 480.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let keys: Vec<String> = rt.elements().into_iter().filter_map(|e| e.key).collect();
        assert!(keys.iter().any(|k| k == "set-quit-install-update"));
        assert!(keys.iter().any(|k| k == "set-cancel-update"));
        assert!(keys.iter().any(|k| k == "set-open-release"));
        let (x, y) = rt.find("set-cancel-update").expect("cancel button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.updates.status, Status::Idle);
    }
}
