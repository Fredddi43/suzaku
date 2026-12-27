//! Desktop update checks run off-thread. Only a normal quit consumes a verified update.
//! Closing a window to the tray keeps the installed programs untouched.

#[cfg(target_os = "linux")]
mod appimage;
mod feed;
mod install;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rune::{El, Tx, text};
use tokio::sync::watch;

use crate::assets;
use crate::settings::{card, setting_row, small_button, toggle_switch};
use crate::state::{DesktopState, JobSlot};
use crate::theme::{PhoenixTheme, TYPE_SUBHEAD};
use install::Pending;

const VERSION: &str = env!("CARGO_PKG_VERSION");
// Source builds and package managers own their binaries. Only GitHub release builds self-install.
const OFFICIAL: bool = match option_env!("SUZAKU_OFFICIAL_DESKTOP_BUILD") {
    Some(value) => matches!(value.as_bytes(), b"1"),
    None => false,
};
const RELEASES: &str = "https://github.com/Fredddi43/suzaku/releases/latest";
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
    job: Option<Job>,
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
        let flag = root.join("desktop-update-failed");
        let installer_failed = state.updates.active && install::cleanup(&root.join("updates"));
        if flag.is_file() || installer_failed {
            state.updates.status = Status::Error(
                "The last update could not be installed. Close other copies of Suzaku or download the release manually.",
            );
            let _ = std::fs::remove_file(flag);
        }
    }
}

async fn check(task: Task) -> Result<Outcome, &'static str> {
    let client = feed::client()?;
    let bytes = feed::latest(&client).await?;
    let Some(manifest) = feed::verify(&bytes)? else {
        return Ok(Outcome::Current);
    };
    if !self_updates() || task == Task::Check {
        return Ok(Outcome::Available(manifest.version));
    }
    let pending = Pending::new(&manifest)?;
    feed::download(&client, &manifest, &pending.name, &pending.path()).await?;
    Ok(Outcome::Ready(pending))
}

async fn run(task: Task, mut cancel: watch::Receiver<bool>) -> Result<Outcome, &'static str> {
    // Dropping the fetch future interrupts connection setup and stalled downloads too.
    tokio::select! {
        biased;
        _ = cancel.changed() => Err("Update cancelled."),
        response = check(task) => response,
    }
}

fn start(state: &mut DesktopState, task: Task) {
    if state.updates.job.is_some() || matches!(state.updates.status, Status::Ready(_)) {
        return;
    }
    let result = Arc::new(Mutex::new(None));
    let (cancel, receiver) = watch::channel(false);
    let job = Job {
        result: result.clone(),
        cancel,
    };
    let waker = state.waker.clone();
    let spawned = std::thread::Builder::new()
        .name("suzaku-update".into())
        .spawn(move || {
            let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "Could not start the update check.")?
                    .block_on(run(task, receiver))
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
    if matches!(state.updates.status, Status::Ready(_)) {
        ON_QUIT.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
    state.updates.status = Status::Idle;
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
        let result = job.result.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(outcome) = result {
            state.updates.job = None;
            state.updates.status = match outcome {
                Ok(Outcome::Current) => Status::Current,
                Ok(Outcome::Available(version)) => Status::Available(version),
                Ok(Outcome::Ready(update)) => {
                    let version = update.version.clone();
                    *ON_QUIT.lock().unwrap_or_else(|p| p.into_inner()) = Some(update);
                    if !state.lock.locked {
                        state.status_toast =
                            Some(format!("Suzaku {version} will install when you quit."));
                    }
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
        Status::Automatic => "Checking GitHub and downloading any available update…".to_owned(),
        Status::Downloading => "Downloading and verifying the update…".to_owned(),
        Status::Available(v) => format!("Suzaku {v} is available."),
        Status::Ready(v) => format!("Suzaku {v} is verified and ready. Quit to install it."),
        Status::Error(message) => (*message).to_owned(),
    };
    let button = match state.updates.status {
        Status::Checking | Status::Automatic | Status::Downloading | Status::Ready(_) => {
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
        section = section.child(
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
        state.updates.job = Some(Job {
            result: Arc::new(Mutex::new(Some(Ok(Outcome::Current)))),
            cancel,
        });
        state.updates.active = true;
        state.updates.due = Some(Instant::now());
        toggle(&mut state);
        assert!(*receiver.borrow());
        assert!(matches!(
            run(Task::Automatic, receiver).await,
            Err("Update cancelled.")
        ));
        assert!(!poll(&mut state, &mut Tx::default()));
        assert!(state.updates.job.is_none() && state.updates.due.is_none());
        let saved: DesktopPreferences =
            serde_json::from_str(&serde_json::to_string(&state.prefs).unwrap()).unwrap();
        assert!(!saved.automatic_updates);
    }
}
