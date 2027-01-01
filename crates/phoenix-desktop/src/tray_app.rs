//! Suzaku's native system tray icon and its menu, Start at Boot (login item) registration, and
//! the close-to-tray decision.
//!
//! The menu also carries the local Suzaku Server (`suzakud`) controls on every platform: its
//! status, the mobile LAN access toggle, copying the mobile pairing link and opening the pairing
//! dialog. The desktop starts its server with `--tray-fallback`, so these replace the daemon's
//! own (Windows-only) tray icon while Desktop owns a visible tray icon, and the daemon seamlessly
//! takes over the Windows tray if Desktop exits or cannot register an icon.
//!
//! The tray lives on the UI thread (a thread-local), is created in `on_setup` once the event
//! loop runs, and never exists in headless runs (`--snap`, `--demo`, `--scene`) or tests, so
//! every function here is a no-op there. Tray menu picks arrive on the tray's own thread and are
//! forwarded to the app with [`rune::AppHandle`].

use std::cell::RefCell;

use rune::{
    AppHandle, CloseResponse, LoginItemOptions, LoginItemStatus, Tray, TrayEvent, TrayIcon,
    TrayItem, TraySpec, Tx,
};

use crate::state::{DesktopPreferences, DesktopState, JobSlot};

/// Stable tray id (Linux StatusNotifierItem `Id`).
pub const TRAY_ID: &str = "jp.lipphardt.suzaku";
/// Windows `Run` value name and Linux `<app-id>.desktop` autostart file name.
pub const LOGIN_ITEM_APP_ID: &str = "Suzaku";
/// Launch argument that starts Suzaku hidden in the tray (`--hidden` is accepted too).
pub const MINIMIZED_ARG: &str = "--minimized";
/// Plain-language notice shown when Click-Through Overlay cannot be enabled because no visible
/// system tray area is available to display Suzaku's exit icon.
pub const TRAY_UNAVAILABLE_FOR_CLICK_THROUGH: &str =
    "Click-Through Overlay requires a visible system tray icon so you can exit safely";

const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/suzaku-icon-64.png");

/// Tray menu item ids, as they come back in [`TrayEvent::Menu`].
pub mod ids {
    pub const OPEN: &str = "open";
    pub const CLICK_THROUGH: &str = "click-through";
    pub const SYNC_EAGLE: &str = "sync-eagle";
    pub const START_AT_BOOT: &str = "start-at-boot";
    pub const START_MINIMIZED: &str = "start-minimized";
    pub const KEEP_RUNNING: &str = "keep-running";
    pub const QUIT: &str = "quit";
    /// The (never pickable) Suzaku Server status line.
    pub const SERVER_STATUS: &str = "server-status";
    pub const MOBILE_LAN: &str = "mobile-lan";
    pub const COPY_PAIRING_LINK: &str = "copy-pairing-link";
    pub const PAIR_MOBILE: &str = "pair-mobile";
}

/// What the tray's Suzaku Server section shows, from the last reply of the local server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerStatus {
    /// The local `suzakud` answered.
    pub reachable: bool,
    /// Mobile LAN access is on.
    pub lan_enabled: bool,
    /// A mobile pairing link is ready to copy.
    pub has_pairing_link: bool,
    /// Password lock is up: server actions that toggle settings or copy the mobile token stay disabled.
    pub locked: bool,
}

impl ServerStatus {
    /// The status line's text.
    pub fn label(self) -> &'static str {
        match (self.reachable, self.lan_enabled) {
            (false, _) => "Suzaku Server: Not Running",
            (true, false) => "Suzaku Server: Running",
            (true, true) => "Suzaku Server: Running, Mobile Access On",
        }
    }
}

/// The tray menu for the current preferences and server status; `Sync from Another App…` only
/// with an imported library open. `Click-Through Overlay` stays enabled whenever click-through is
/// active (even while password-locked) so users always have a native escape hatch.
pub fn build_tray_menu(
    prefs: &DesktopPreferences,
    has_eagle: bool,
    server: ServerStatus,
    ready_update: Option<&str>,
    click_through: bool,
) -> Vec<TrayItem> {
    let mut menu = vec![
        TrayItem::action(ids::OPEN, "Open Suzaku"),
        TrayItem::check(ids::CLICK_THROUGH, "Click-Through Overlay", click_through)
            .enabled(click_through),
    ];
    if has_eagle {
        menu.push(TrayItem::action(ids::SYNC_EAGLE, "Sync from Another App…"));
    }
    let quit_label = match ready_update {
        Some(version) if !server.locked => format!("Quit & Install Suzaku {version}"),
        _ => "Quit Suzaku".to_string(),
    };
    menu.extend([
        TrayItem::Separator,
        TrayItem::action(ids::SERVER_STATUS, server.label()).enabled(false),
        TrayItem::check(ids::MOBILE_LAN, "Mobile LAN Access", server.lan_enabled)
            .enabled(!server.locked && server.reachable),
        TrayItem::action(ids::COPY_PAIRING_LINK, "Copy Mobile Pairing Link").enabled(
            !server.locked && server.reachable && server.lan_enabled && server.has_pairing_link,
        ),
        TrayItem::action(ids::PAIR_MOBILE, "Pair Mobile Device…"),
        TrayItem::Separator,
        TrayItem::check(ids::START_AT_BOOT, "Start at Boot", prefs.start_at_boot),
        TrayItem::check(
            ids::START_MINIMIZED,
            "Start Minimized",
            prefs.start_minimized,
        ),
        TrayItem::check(
            ids::KEEP_RUNNING,
            "Keep Running in Background",
            prefs.keep_running_in_background,
        ),
        TrayItem::Separator,
        TrayItem::action(ids::QUIT, quit_label),
    ]);
    menu
}

/// What a tray click or menu pick asks the app to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    /// Show, restore and focus the window (with a Wayland activation token when one came).
    Open(Option<String>),
    /// Exit click-through overlay mode and restore normal pointer input (allowed even when locked).
    DisableClickThrough,
    /// Open the window on the "Sync from another app" list.
    SyncFromApp,
    ToggleStartAtBoot,
    ToggleStartMinimized,
    ToggleKeepRunning,
    /// Turn the local server's mobile LAN access on or off.
    ToggleMobileLan,
    /// Copy the mobile pairing link (it carries the mobile token) to the clipboard.
    CopyPairingLink,
    /// Open the window on the mobile pairing dialog.
    PairMobile,
    Quit,
}

/// Maps a tray event to its command; unknown menu ids map to nothing.
pub fn tray_command(event: &TrayEvent) -> Option<TrayCommand> {
    match event {
        TrayEvent::Activate { token } => Some(TrayCommand::Open(token.clone())),
        TrayEvent::Menu(id) => match id.as_str() {
            ids::OPEN => Some(TrayCommand::Open(None)),
            ids::CLICK_THROUGH => Some(TrayCommand::DisableClickThrough),
            ids::SYNC_EAGLE => Some(TrayCommand::SyncFromApp),
            ids::START_AT_BOOT => Some(TrayCommand::ToggleStartAtBoot),
            ids::START_MINIMIZED => Some(TrayCommand::ToggleStartMinimized),
            ids::KEEP_RUNNING => Some(TrayCommand::ToggleKeepRunning),
            ids::MOBILE_LAN => Some(TrayCommand::ToggleMobileLan),
            ids::COPY_PAIRING_LINK => Some(TrayCommand::CopyPairingLink),
            ids::PAIR_MOBILE => Some(TrayCommand::PairMobile),
            ids::QUIT => Some(TrayCommand::Quit),
            _ => None,
        },
        _ => None,
    }
}

/// Runs `command` against the app from the tray's thread. `open` (not `show`) restores a
/// minimized window and brings it to the front; `activate` does the same with a token.
fn dispatch(handle: &AppHandle<DesktopState>, command: TrayCommand) {
    match command {
        TrayCommand::Open(token) => {
            handle.update(|s, _| {
                apply_state_command(s, &TrayCommand::Open(None));
            });
            match token {
                Some(token) => handle.activate(token),
                None => handle.open(),
            }
        }
        TrayCommand::DisableClickThrough => {
            handle.update(|s, _| {
                apply_state_command(s, &TrayCommand::DisableClickThrough);
            });
        }
        TrayCommand::SyncFromApp | TrayCommand::PairMobile => {
            handle.open();
            handle.update(move |s, _| {
                apply_state_command(s, &command);
            });
        }
        TrayCommand::CopyPairingLink => handle.update(|s, tx| {
            if let Some(link) = pairing_link_to_copy(s) {
                tx.copy(link);
                s.status_toast_filter = None;
                s.status_toast = Some("Copied the mobile pairing link".to_string());
            }
        }),
        TrayCommand::ToggleStartAtBoot
        | TrayCommand::ToggleStartMinimized
        | TrayCommand::ToggleKeepRunning
        | TrayCommand::ToggleMobileLan => {
            handle.update(move |s, _| {
                apply_state_command(s, &command);
            });
        }
        TrayCommand::Quit => {
            handle.update(|s, tx| {
                s.flush_dirty_boards_save();
                phoenix_ai::llama_runtime::kill_all_servers();
                crate::plugin_jobs::global().shutdown();
                tx.quit();
            });
        }
    }
}

/// Runs a tray command that changes data or settings. While the password lock is up the tray
/// may still open the window (to the lock screen), disable click-through overlay, or quit, but
/// nothing else: a locked app must not sync from another app or flip its own settings behind the
/// lock. `true` when it ran.
pub fn apply_state_command(state: &mut DesktopState, command: &TrayCommand) -> bool {
    if matches!(command, TrayCommand::DisableClickThrough) {
        return state.set_click_through(false);
    }
    if matches!(command, TrayCommand::Open(_)) {
        // Always attempt the native disable unconditionally even if state thinks click-through is
        // already off, so a prior failed disable or stale flag can never trap pointer input.
        let was = state.click_through || crate::window_pin::is_click_through();
        let cleared = state.set_click_through(false);
        return was && cleared;
    }
    if state.is_locked() {
        return false;
    }
    match command {
        // There is no library to sync into while it is still opening (or failed to).
        TrayCommand::SyncFromApp if state.library_is_opening() => return false,
        TrayCommand::SyncFromApp => state.open_dialog(crate::dialogs::Dialog::SyncSources),
        TrayCommand::ToggleStartAtBoot => state.toggle_start_at_boot(),
        TrayCommand::ToggleStartMinimized => state.toggle_start_minimized(),
        TrayCommand::ToggleKeepRunning => state.toggle_keep_running_in_background(),
        // Nothing to toggle without a server, nor while a change is still on its way.
        TrayCommand::ToggleMobileLan if !state.pairing_daemon_reachable || state.pairing_busy => {
            return false;
        }
        TrayCommand::ToggleMobileLan => state.toggle_pairing_lan(!state.pairing_lan_enabled),
        TrayCommand::PairMobile => state.open_pairing_modal(),
        // Handled above or outside state mutation.
        TrayCommand::CopyPairingLink
        | TrayCommand::DisableClickThrough
        | TrayCommand::Open(_)
        | TrayCommand::Quit => return false,
    }
    true
}

/// The mobile pairing link the tray's Copy item puts on the clipboard (the custom address from
/// the pairing dialog applied), or `None` while locked, with LAN access off or no link known.
pub fn pairing_link_to_copy(state: &DesktopState) -> Option<String> {
    if state.is_locked() || !state.pairing_daemon_reachable || !state.pairing_lan_enabled {
        return None;
    }
    state.effective_pairing_uri()
}

/// `(start_at_boot, start_minimized, keep_running, has_eagle, server, ready_update, click_through)`:
/// what the shown menu reflects.
type MenuKey = (bool, bool, bool, bool, ServerStatus, Option<String>, bool);

fn menu_key(
    prefs: &DesktopPreferences,
    has_eagle: bool,
    server: ServerStatus,
    ready_update: Option<&str>,
    click_through: bool,
) -> MenuKey {
    (
        prefs.start_at_boot,
        prefs.start_minimized,
        prefs.keep_running_in_background,
        has_eagle,
        server,
        (!server.locked)
            .then_some(ready_update)
            .flatten()
            .map(str::to_owned),
        click_through,
    )
}

struct LiveTray {
    tray: Tray,
    shown: MenuKey,
    #[cfg(target_os = "windows")]
    installed_at_s: Option<f64>,
    #[cfg(target_os = "windows")]
    last_reg_retry_s: Option<f64>,
}

/// Cross-thread flag advertising whether Suzaku Desktop currently owns a visible native tray
/// icon, so the background MCP bridge thread can tell `suzakud` via `/api/desktop/poll?tray=0|1`.
static DESKTOP_TRAY_VISIBLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set when Suzaku launches `.windowless()` (`--minimized` / Start Minimized) so that if the OS
/// later confirms no tray host exists (e.g. Linux without AppIndicator once `HostChanged(false)`
/// arrives), the window opens automatically instead of leaving the app unreachable.
static STARTED_MINIMIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records whether this launch started hidden in the tray (`.windowless()`).
#[cfg_attr(test, allow(dead_code))]
pub fn set_started_minimized(minimized: bool) {
    STARTED_MINIMIZED.store(minimized, std::sync::atomic::Ordering::Release);
}

/// Whether Suzaku Desktop currently owns a visible native tray icon (safe to call from any thread).
#[cfg_attr(test, allow(dead_code))]
pub fn tray_visible_for_bridge() -> bool {
    DESKTOP_TRAY_VISIBLE.load(std::sync::atomic::Ordering::Acquire)
}

thread_local! {
    /// The app handle `on_setup` creates the tray with (set by `main` before `run`).
    static HANDLE: RefCell<Option<AppHandle<DesktopState>>> = const { RefCell::new(None) };
    static TRAY: RefCell<Option<LiveTray>> = const { RefCell::new(None) };
}

/// Hands the running app's handle to [`install_tray`]. Called by `main` before `run`.
pub fn prepare(handle: AppHandle<DesktopState>) {
    HANDLE.with(|h| *h.borrow_mut() = Some(handle));
}

/// The decoded multi-resolution tray icon (crisp `16`, `24`, `32`, `44`, `64` px bitmaps so
/// Windows `SM_CXSMICON` at 100%/150%/200% DPI, macOS menu bar, and Linux SNI each pick an exact
/// representation instead of scaling a single 64×64 bitmap).
pub fn tray_icon() -> Result<TrayIcon, String> {
    let mut icon = TrayIcon::from_png_resized(TRAY_ICON_PNG, 32)
        .or_else(|_| TrayIcon::from_png(TRAY_ICON_PNG))
        .map_err(|e| e.to_string())?;
    for size in [16u32, 24, 44, 64] {
        if let Ok(variant) = TrayIcon::from_png_resized(TRAY_ICON_PNG, size) {
            icon = icon.with_representation(variant);
        }
    }
    Ok(icon)
}

/// Creates the native tray icon (on the UI thread, inside the running event loop). Without a
/// prepared handle (headless runs, tests) it does nothing and reports so.
pub fn install_tray(
    prefs: &DesktopPreferences,
    has_eagle: bool,
    server: ServerStatus,
    ready_update: Option<&str>,
    click_through: bool,
) -> Result<(), String> {
    let Some(handle) = HANDLE.with(|h| h.borrow().clone()) else {
        return Err("no app handle".to_string());
    };
    let spec = TraySpec::new(TRAY_ID, "Suzaku", tray_icon()?)
        .tooltip("Suzaku")
        .menu(build_tray_menu(
            prefs,
            has_eagle,
            server,
            ready_update,
            click_through,
        ));
    let wake_handle = handle.clone();
    let tray = Tray::new(spec, move |event| {
        if let TrayEvent::HostChanged(shown) = event {
            DESKTOP_TRAY_VISIBLE.store(shown, std::sync::atomic::Ordering::Release);
            if !shown
                && STARTED_MINIMIZED.swap(false, std::sync::atomic::Ordering::AcqRel)
                && cfg!(target_os = "linux")
            {
                // Started windowless on Linux, and the D-Bus probe confirmed no tray host is
                // available to reopen the app: show the window now.
                handle.open();
            }
            handle.wake();
            return;
        }
        if let Some(command) = tray_command(&event) {
            dispatch(&handle, command);
        }
    })
    .map_err(|e| e.to_string())?;
    let visible = tray.host_shown() != Some(false);
    DESKTOP_TRAY_VISIBLE.store(visible, std::sync::atomic::Ordering::Release);
    if !visible {
        // Ensure `on_poll` runs `poll_tray_registration` promptly even when `.windowless()`.
        wake_handle.wake();
    }
    TRAY.with(|t| {
        *t.borrow_mut() = Some(LiveTray {
            tray,
            shown: menu_key(prefs, has_eagle, server, ready_update, click_through),
            #[cfg(target_os = "windows")]
            installed_at_s: None,
            #[cfg(target_os = "windows")]
            last_reg_retry_s: None,
        });
    });
    Ok(())
}

/// Keeps `DESKTOP_TRAY_VISIBLE` in sync on every platform and, on Windows, re-attempts native
/// tray registration while `Shell_NotifyIconW(NIM_ADD)` stays in `IconState::Pending` (e.g., at
/// boot before Explorer is ready, since `set_menu` does not post an `UPDATE` retry).
/// Returns the remaining wake duration while Windows registration is still pending.
#[cfg_attr(test, allow(dead_code))]
pub fn poll_tray_registration(now_s: f64) -> Option<std::time::Duration> {
    TRAY.with(|t| {
        let mut guard = t.borrow_mut();
        let live = guard.as_mut()?;
        let shown = live.tray.host_shown();
        let visible = shown != Some(false);
        DESKTOP_TRAY_VISIBLE.store(visible, std::sync::atomic::Ordering::Release);
        #[cfg(target_os = "windows")]
        {
            if shown != Some(false) {
                live.installed_at_s = None;
                live.last_reg_retry_s = None;
                return None;
            }
            let installed_at = *live.installed_at_s.get_or_insert(now_s);
            let interval_s = if now_s - installed_at < 30.0 {
                2.0
            } else {
                15.0
            };
            let wait_s = match live.last_reg_retry_s {
                Some(last) if now_s >= last && now_s - last < interval_s => {
                    (interval_s - (now_s - last)).max(0.1)
                }
                _ => {
                    live.last_reg_retry_s = Some(now_s);
                    // Triggers Rune's `UPDATE` (`NIM_ADD` while `IconState::Pending` on Windows).
                    live.tray.set_tooltip("Suzaku");
                    interval_s
                }
            };
            Some(std::time::Duration::from_secs_f64(wait_s))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = now_s;
            None
        }
    })
}

/// The prepared app handle, for showing the window when the tray could not be created.
#[cfg_attr(test, allow(dead_code))]
pub fn app_handle() -> Option<AppHandle<DesktopState>> {
    HANDLE.with(|h| h.borrow().clone())
}

/// Brings the window up (restoring it from the tray or a minimized start). No-op without a
/// prepared app handle (headless runs, tests, which only count the call).
pub fn show_window() {
    #[cfg(test)]
    TEST_WINDOW_SHOWS.with(|c| c.set(c.get() + 1));
    if let Some(handle) = app_handle() {
        handle.open();
    }
}

/// Removes the tray icon (after `run` returns).
pub fn remove_tray() {
    DESKTOP_TRAY_VISIBLE.store(false, std::sync::atomic::Ordering::Release);
    TRAY.with(|t| t.borrow_mut().take());
    HANDLE.with(|h| h.borrow_mut().take());
}

/// Whether a native tray icon is up and shown by the OS tray host, so a closed window can still
/// be reopened.
pub fn tray_is_live() -> bool {
    #[cfg(test)]
    if let Some(live) = TEST_TRAY_LIVE.with(std::cell::Cell::get) {
        return live;
    }
    TRAY.with(|t| {
        t.borrow()
            .as_ref()
            .is_some_and(|live| live.tray.host_shown() != Some(false))
    })
}

/// Cached availability of a native system tray host capable of showing the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayHostAvailability {
    /// Host confirmed present (always true on Windows/macOS, or confirmed via D-Bus on Linux).
    Available,
    /// No visible host registered (e.g. vanilla GNOME without AppIndicator, or timed out).
    #[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
    Unavailable,
    /// Initial async probe is still running; caller should wait for poll wakeup.
    #[cfg_attr(not(all(not(test), target_os = "linux")), allow(dead_code))]
    Pending,
}

#[cfg(any(target_os = "linux", test))]
struct ClearInFlightGuard {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

#[cfg(any(target_os = "linux", test))]
impl Drop for ClearInFlightGuard {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(wake) = &self.waker {
            wake();
        }
    }
}

/// Non-blocking tray-host probe state shared with background worker threads.
/// Uses a generation counter so a stale "host lost" result from an earlier session can never
/// disable a newly enabled click-through session, and a [`ClearInFlightGuard`] so `in_flight`
/// always clears on completion, timeout, panic, or spawn failure.
struct TrayHostMonitor {
    #[cfg_attr(not(all(not(test), target_os = "linux")), allow(dead_code))]
    cached: Option<bool>,
    generation: u64,
    #[cfg(any(target_os = "linux", test))]
    #[cfg_attr(test, allow(dead_code))]
    last_probe_s: f64,
    #[cfg(any(target_os = "linux", test))]
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    completed: std::sync::Arc<std::sync::Mutex<Option<(u64, bool)>>>,
    pending_enable: bool,
}

impl TrayHostMonitor {
    fn new() -> Self {
        Self {
            cached: None,
            generation: 1,
            #[cfg(any(target_os = "linux", test))]
            last_probe_s: -10.0,
            #[cfg(any(target_os = "linux", test))]
            in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            completed: std::sync::Arc::new(std::sync::Mutex::new(None)),
            pending_enable: false,
        }
    }

    fn drain_completed(&mut self) -> Option<(u64, bool)> {
        let item = self
            .completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some((gen_id, alive)) = item
            && gen_id == self.generation
        {
            self.cached = Some(alive);
            return Some((gen_id, alive));
        }
        None
    }

    fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        *self.completed.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.pending_enable = false;
        self.generation
    }

    #[cfg(any(target_os = "linux", test))]
    fn spawn_probe_with(
        &mut self,
        waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
        probe: impl FnOnce() -> bool + Send + 'static,
    ) -> bool {
        use std::sync::atomic::Ordering;
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        let gen_id = self.generation;
        let in_flight = std::sync::Arc::clone(&self.in_flight);
        let completed = std::sync::Arc::clone(&self.completed);
        let spawned = std::thread::Builder::new()
            .name("suzaku-tray-host".into())
            .spawn(move || {
                let _guard = ClearInFlightGuard {
                    flag: in_flight,
                    waker,
                };
                let alive =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(probe)).unwrap_or(false);
                *completed.lock().unwrap_or_else(|e| e.into_inner()) = Some((gen_id, alive));
            });
        if spawned.is_err() {
            self.in_flight.store(false, Ordering::SeqCst);
            return false;
        }
        true
    }
}

thread_local! {
    static TRAY_HOST_MONITOR: RefCell<TrayHostMonitor> = RefCell::new(TrayHostMonitor::new());
}

/// Starts an asynchronous tray-host check right after installing the tray icon so cached host
/// availability is ready before the user toggles Click-Through Overlay. No-op off Linux.
#[cfg_attr(test, allow(dead_code))]
pub fn start_tray_host_probe(waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) {
    #[cfg(all(not(test), target_os = "linux"))]
    {
        TRAY_HOST_MONITOR.with(|cell| {
            let mut m = cell.borrow_mut();
            m.spawn_probe_with(
                waker,
                phoenix_media::tray_host::status_notifier_host_registered,
            );
        });
    }
    #[cfg(not(all(not(test), target_os = "linux")))]
    {
        let _ = waker;
    }
}

/// Marks the start of a new click-through session, invalidating any in-flight or buffered
/// "host lost" probe result from an earlier session.
pub fn begin_click_through_session(waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) {
    TRAY_HOST_MONITOR.with(|cell| {
        let mut m = cell.borrow_mut();
        m.bump_generation();
        #[cfg(all(not(test), target_os = "linux"))]
        {
            m.last_probe_s = -10.0;
            m.spawn_probe_with(
                waker,
                phoenix_media::tray_host::status_notifier_host_registered,
            );
        }
        #[cfg(not(all(not(test), target_os = "linux")))]
        let _ = waker;
    });
}

/// Non-blocking check for whether a visible system tray host is registered. Never runs a
/// blocking D-Bus call on the UI thread when a waker is present: returns
/// [`TrayHostAvailability::Pending`] while the first background probe is in flight and arms
/// `pending_enable` so [`poll_click_through_tray_host`] finishes enabling once confirmed.
pub fn check_tray_host_for_enable(
    waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> TrayHostAvailability {
    #[cfg(test)]
    {
        if let Some(host) = TEST_TRAY_HOST_LIVE.with(std::cell::Cell::get) {
            return if host {
                TrayHostAvailability::Available
            } else {
                TrayHostAvailability::Unavailable
            };
        }
        if TEST_TRAY_LIVE.with(std::cell::Cell::get) == Some(true) {
            return TrayHostAvailability::Available;
        }
        let _ = waker;
        TrayHostAvailability::Unavailable
    }
    #[cfg(not(test))]
    {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = waker;
            TrayHostAvailability::Available
        }
        #[cfg(target_os = "linux")]
        {
            TRAY_HOST_MONITOR.with(|cell| {
                let mut m = cell.borrow_mut();
                let _ = m.drain_completed();
                match m.cached {
                    Some(true) => TrayHostAvailability::Available,
                    Some(false) => {
                        // Trigger an async re-probe in case a tray extension was just enabled.
                        m.spawn_probe_with(
                            waker,
                            phoenix_media::tray_host::status_notifier_host_registered,
                        );
                        TrayHostAvailability::Unavailable
                    }
                    None => {
                        if let Some(w) = waker {
                            m.pending_enable = true;
                            m.spawn_probe_with(
                                Some(w),
                                phoenix_media::tray_host::status_notifier_host_registered,
                            );
                            TrayHostAvailability::Pending
                        } else {
                            // Headless/no-waker fallback (still strictly bounded to 500 ms).
                            let alive = phoenix_media::tray_host::status_notifier_host_registered();
                            m.cached = Some(alive);
                            if alive {
                                TrayHostAvailability::Available
                            } else {
                                TrayHostAvailability::Unavailable
                            }
                        }
                    }
                }
            })
        }
    }
}

/// Polls Linux system tray host liveness while click-through is active (or while an initial
/// async enable check is pending) so disappearing panels automatically disable click-through
/// instead of trapping input. Returns a wake duration while monitoring is active.
pub fn poll_click_through_tray_host(
    state: &mut DesktopState,
    now_s: f64,
) -> Option<std::time::Duration> {
    // First apply any completed async probe result for the current generation.
    let (drained, pending_enable) = TRAY_HOST_MONITOR.with(|cell| {
        let mut m = cell.borrow_mut();
        let drained = m.drain_completed();
        let pending = m.pending_enable;
        if pending && drained.is_some() {
            m.pending_enable = false;
        }
        (drained, pending)
    });

    if pending_enable {
        if let Some((_, alive)) = drained {
            if alive {
                let _ = state.set_click_through(true);
            } else {
                state.status_toast = Some(TRAY_UNAVAILABLE_FOR_CLICK_THROUGH.to_string());
            }
        } else {
            return Some(std::time::Duration::from_millis(100));
        }
    }

    if !state.click_through {
        return None;
    }
    if !tray_is_live() {
        if state.set_click_through(false) {
            state.status_toast = Some(
                "Click-Through Overlay turned off because the system tray icon is no longer running"
                    .to_string(),
            );
        }
        return None;
    }

    if let Some((_, false)) = drained {
        if state.set_click_through(false) {
            state.status_toast = Some(
                "Click-Through Overlay turned off because the system tray disappeared".to_string(),
            );
        }
        return None;
    }

    #[cfg(test)]
    {
        let _ = now_s;
        if TEST_TRAY_HOST_LIVE.with(std::cell::Cell::get) == Some(false)
            && state.set_click_through(false)
        {
            state.status_toast = Some(
                "Click-Through Overlay turned off because the system tray disappeared".to_string(),
            );
        }
        None
    }
    #[cfg(not(test))]
    {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = now_s;
            None
        }
        #[cfg(target_os = "linux")]
        {
            const PROBE_INTERVAL_S: f64 = 2.0;
            TRAY_HOST_MONITOR.with(|cell| {
                let mut m = cell.borrow_mut();
                if now_s - m.last_probe_s >= PROBE_INTERVAL_S || now_s < m.last_probe_s {
                    m.last_probe_s = now_s;
                    m.spawn_probe_with(
                        state.waker.clone(),
                        phoenix_media::tray_host::status_notifier_host_registered,
                    );
                }
            });
            Some(std::time::Duration::from_secs(2))
        }
    }
}

/// Updates the live tray menu's checkmarks and items when they changed (cheap to call every
/// poll); no-op without a tray.
pub fn sync_tray_menu(
    prefs: &DesktopPreferences,
    has_eagle: bool,
    server: ServerStatus,
    ready_update: Option<&str>,
    click_through: bool,
) {
    let key = menu_key(prefs, has_eagle, server, ready_update, click_through);
    TRAY.with(|t| {
        if let Some(live) = t.borrow_mut().as_mut()
            && live.shown != key
        {
            live.tray.set_menu(build_tray_menu(
                prefs,
                has_eagle,
                server,
                ready_update,
                click_through,
            ));
            live.shown = key;
        }
    });
}

#[cfg(test)]
thread_local! {
    static TEST_TRAY_LIVE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_TRAY_HOST_LIVE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    static TEST_WINDOW_SHOWS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// How many times [`show_window`] ran on this test thread.
#[cfg(test)]
pub fn window_shows_for_test() -> u32 {
    TEST_WINDOW_SHOWS.with(std::cell::Cell::get)
}

/// Pretends a tray is (or is not) up on this test thread.
#[cfg(test)]
pub fn set_tray_live_for_test(live: Option<bool>) {
    TEST_TRAY_LIVE.with(|c| c.set(live));
}

/// Pretends a native tray host (e.g. Linux StatusNotifierWatcher host) is or is not registered.
#[cfg(test)]
pub fn set_tray_host_live_for_test(live: Option<bool>) {
    TEST_TRAY_HOST_LIVE.with(|c| c.set(live));
}

// ── Lifecycle ────────────────────────────────────────────────────────────────────────────

/// Whether Suzaku starts hidden in the tray: never headless, else when `--minimized` /
/// `--hidden` was passed or Start Minimized is on.
pub fn starts_minimized(headless: bool, cli_minimized: bool, pref_start_minimized: bool) -> bool {
    !headless && (cli_minimized || pref_start_minimized)
}

/// Whether `args` asks to start hidden in the tray.
pub fn cli_wants_minimized<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_ref(), MINIMIZED_ARG | "--hidden"))
}

/// What closing the window does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Keep running: the window hides to the tray.
    Hide,
    /// Quit the app.
    Quit,
}

/// Closing the window hides Suzaku to the tray only when Keep Running in Background is on and a
/// tray icon is there to bring it back; otherwise it quits.
pub fn hides_on_close(keep_running_in_background: bool, tray_live: bool) -> bool {
    keep_running_in_background && tray_live
}

/// The close decision for the current preferences and tray.
pub fn close_action(keep_running_in_background: bool, tray_live: bool) -> CloseAction {
    if hides_on_close(keep_running_in_background, tray_live) {
        CloseAction::Hide
    } else {
        CloseAction::Quit
    }
}

/// Runs `quit` when closing the window should quit the app.
fn handle_close(state: &DesktopState, quit: impl FnOnce()) {
    if close_action(state.prefs.keep_running_in_background, tray_is_live()) == CloseAction::Quit {
        crate::plugin_jobs::global().shutdown();
        quit();
    }
}

/// `App::on_close_request`: the app always runs with `keep_running`, so a plain close hides the
/// window; when it should not stay in the background, this quits instead.
pub fn on_close_request(state: &mut DesktopState, tx: &mut Tx) -> CloseResponse {
    state.flush_dirty_boards_save();
    state.flush_siglip2_index_on_close();
    if close_response(state, tray_is_live()) == CloseAction::Quit {
        phoenix_ai::llama_runtime::kill_all_servers();
        crate::plugin_jobs::global().shutdown();
        tx.quit();
    }
    CloseResponse::Close
}

/// What closing the window does for the current preferences; hiding to the tray also locks the
/// app first when "Lock when hidden" is on and a password is set.
fn close_response(state: &mut DesktopState, tray_live: bool) -> CloseAction {
    let action = close_action(state.prefs.keep_running_in_background, tray_live);
    if action == CloseAction::Hide && state.prefs.lock.lock_on_hide && state.has_password() {
        state.lock_now();
    }
    action
}

/// `App::on_close`: the same decision for every close path (its `Tx::quit` always quits).
pub fn on_close(state: &mut DesktopState, tx: &mut Tx) {
    state.flush_dirty_boards_save();
    state.flush_siglip2_index_on_close();
    handle_close(state, || {
        phoenix_ai::llama_runtime::kill_all_servers();
        tx.quit()
    });
}

/// For tests: whether closing would quit, observed through the same path the hooks use.
#[cfg(test)]
pub fn close_would_quit(state: &DesktopState) -> bool {
    let mut quit = false;
    handle_close(state, || quit = true);
    quit
}

// ── Start at Boot ────────────────────────────────────────────────────────────────────────

/// The login item Suzaku registers: its own id and name, plus `--minimized` when it should
/// start hidden in the tray (Windows and Linux; macOS ignores launch arguments).
pub fn login_item_options(start_minimized: bool) -> LoginItemOptions {
    let options = LoginItemOptions::new()
        .app_id(LOGIN_ITEM_APP_ID)
        .display_name("Suzaku");
    if start_minimized {
        options.arg(MINIMIZED_ARG)
    } else {
        options
    }
}

/// A finished login-item registration: what was asked and what the OS answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginItemOutcome {
    pub requested: bool,
    pub result: Result<LoginItemStatus, String>,
    /// A read of the system state at startup, not the answer to a change the user asked for:
    /// it corrects the preference but never raises a note.
    pub observed: bool,
    /// What was done to the daemon's own autostart entry alongside (Windows only).
    pub daemon: DaemonAutostartChange,
}

impl LoginItemOutcome {
    /// What the system reports at startup (nothing was requested): reconciles the preference
    /// with the real login-item state, silently.
    pub fn observed(status: LoginItemStatus) -> Self {
        let requested = matches!(
            status,
            LoginItemStatus::Enabled | LoginItemStatus::RequiresApproval
        );
        Self {
            requested,
            result: Ok(status),
            observed: true,
            daemon: DaemonAutostartChange::Unchanged,
        }
    }

    /// Whether Suzaku really is registered now (a registration waiting for approval counts).
    pub fn effective_enabled(&self) -> Option<bool> {
        match &self.result {
            Ok(LoginItemStatus::Enabled | LoginItemStatus::RequiresApproval) => Some(true),
            Ok(
                LoginItemStatus::Disabled
                | LoginItemStatus::NotFound
                | LoginItemStatus::Unsupported,
            ) => Some(false),
            Err(_) => Some(!self.requested),
        }
    }

    /// A note for the user when the change did not fully apply.
    pub fn note(&self) -> Option<String> {
        if self.observed {
            return None;
        }
        match &self.result {
            Ok(LoginItemStatus::Enabled) if self.requested => None,
            Ok(LoginItemStatus::Disabled) if !self.requested => None,
            Ok(LoginItemStatus::RequiresApproval) => Some(
                "Start at Boot needs approval: allow Suzaku in System Settings → Login Items \
                 (or Task Manager → Startup apps)"
                    .to_string(),
            ),
            Ok(LoginItemStatus::NotFound) => {
                Some("Start at Boot needs the installed Suzaku app".to_string())
            }
            Ok(LoginItemStatus::Unsupported) => {
                Some("Start at Boot is not supported on this system".to_string())
            }
            Ok(status) => Some(format!("Start at Boot is {status:?}")),
            Err(e) => Some(format!("Could not change Start at Boot: {e}")),
        }
    }
}

// ── The daemon's own autostart entry ─────────────────────────────────────────────────────

/// The daemon's own `HKCU\…\Run` values on Windows (`suzakud`'s tray "Start with Windows", and
/// the pre-rebrand name). With Start at Boot on, Suzaku starts the daemon itself — without its
/// tray icon, since Suzaku owns the tray — so these would only add a second icon at login.
///
/// Policy, applied both when Start at Boot is toggled and when Suzaku starts and reads the real
/// login-item state: while Suzaku's login item is registered the daemon's entries are removed
/// (their exact command, arguments included, is remembered in the preferences); once Suzaku's
/// login item is not registered any more and an entry was removed by us, it is written back
/// *exactly as it was* — so turning Start at Boot off never leaves the daemon's own autostart
/// half-removed. An entry the user enables later through the daemon's tray is left alone.
/// Writing it needs its own registry access: `rune`'s login item always targets the running
/// executable (`suzaku.exe`), never `suzakud.exe`.
#[cfg_attr(not(windows), allow(dead_code))]
const DAEMON_AUTOSTART_IDS: [&str; 2] = ["SuzakuServer", "PhoenixServer"];

/// What the reconcile did to the daemon's entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DaemonAutostartChange {
    #[default]
    Unchanged,
    /// The entry was removed; this is the command it held (to be written back later).
    Removed { command: String },
    /// The saved entry is no longer owed (written back, or the user re-created one).
    Restored,
}

/// The Run values of the current user, abstracted so the policy is tested off Windows.
#[cfg_attr(not(windows), allow(dead_code))]
pub trait RunValues {
    /// The command stored under `name`.
    fn read(&self, name: &str) -> Option<String>;
    fn write(&self, name: &str, command: &str) -> bool;
    fn delete(&self, name: &str) -> bool;
}

/// The remembered form of a removed entry: the plain command for the current name (what older
/// builds stored), `<name>\t<command>` for the legacy one, so it is restored under its own name.
fn remembered(id: &str, command: &str) -> String {
    if id == DAEMON_AUTOSTART_IDS[0] {
        command.to_string()
    } else {
        format!("{id}\t{command}")
    }
}

/// Inverse of [`remembered`]: the value name and the command.
fn forgotten(saved: &str) -> (&str, &str) {
    saved
        .split_once('\t')
        .filter(|(id, _)| DAEMON_AUTOSTART_IDS.contains(id))
        .unwrap_or((DAEMON_AUTOSTART_IDS[0], saved))
}

/// What is remembered for every daemon entry that was present: one entry keeps the form of
/// [`remembered`]; two (both names registered) are joined as `<name>\t<command>` lines so each
/// is written back under its own name.
fn remembered_all(present: &[(&str, String)]) -> String {
    if let [(id, command)] = present {
        return remembered(id, command);
    }
    present
        .iter()
        .map(|(id, command)| format!("{id}\t{command}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Inverse of [`remembered_all`].
fn forgotten_all(saved: &str) -> Vec<(&str, &str)> {
    saved
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(forgotten)
        .collect()
}

/// The union of two remembered forms, `newer` winning where both name the same entry: what a
/// settings save keeps when its in-memory copy (`stale`) and the one a worker persisted
/// meanwhile (`newer`) differ, so neither a one-entry copy nor a later two-entry one is lost.
pub fn merge_remembered(stale: &str, newer: &str) -> String {
    let mut merged: Vec<(&str, &str)> = Vec::new();
    for (id, command) in forgotten_all(stale).into_iter().chain(forgotten_all(newer)) {
        match merged.iter_mut().find(|(known, _)| *known == id) {
            Some(slot) => slot.1 = command,
            None => merged.push((id, command)),
        }
    }
    merged.sort_by_key(|(id, _)| DAEMON_AUTOSTART_IDS.iter().position(|known| known == id));
    let present: Vec<(&str, String)> = merged
        .into_iter()
        .map(|(id, command)| (id, command.to_string()))
        .collect();
    remembered_all(&present)
}

/// Applies the policy above. `os_enabled`: Suzaku's login item is registered (or waiting for
/// approval). `saved`: the command removed earlier (in the [`remembered`] form). `persist`
/// stores that form durably (the preferences file) and says whether it did: it is called
/// *before* the registry value is deleted, so a crash or a failed save in between can never
/// leave an entry removed that nobody remembers; when it fails the entry is left alone.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn reconcile_daemon_autostart(
    os_enabled: bool,
    saved: Option<&str>,
    run: &dyn RunValues,
    persist: &dyn Fn(&str) -> bool,
) -> DaemonAutostartChange {
    let present: Vec<(&str, String)> = DAEMON_AUTOSTART_IDS
        .iter()
        .filter_map(|id| run.read(id).map(|cmd| (*id, cmd)))
        .collect();
    if os_enabled {
        let Some((id, command)) = present.first() else {
            return DaemonAutostartChange::Unchanged;
        };
        let _ = (id, command);
        let command = remembered_all(&present);
        if saved != Some(command.as_str()) && !persist(&command) {
            return DaemonAutostartChange::Unchanged;
        }
        let mut all_gone = true;
        for (id, _) in &present {
            all_gone &= run.delete(id);
        }
        // Remembered only when it really went away.
        return if all_gone {
            DaemonAutostartChange::Removed { command }
        } else {
            DaemonAutostartChange::Unchanged
        };
    }
    let Some(saved) = saved else {
        return DaemonAutostartChange::Unchanged;
    };
    if present.is_empty() {
        let entries = forgotten_all(saved);
        // Every entry that was removed comes back; a partial restore is retried next time.
        if !entries.is_empty() && entries.iter().all(|(id, command)| run.write(id, command)) {
            return DaemonAutostartChange::Restored;
        }
        return DaemonAutostartChange::Unchanged;
    }
    // Someone (the daemon's tray) registered it again meanwhile: nothing is owed any more.
    DaemonAutostartChange::Restored
}

/// Stores the removed entry in the preferences file (read–modify–write, so nothing else in it
/// is rewritten from a stale copy) and reads it back; `true` only when it is really there.
#[cfg(windows)]
fn persist_removed_daemon_autostart(saved: &str) -> bool {
    crate::state::DesktopPreferences::persist_daemon_autostart_removed(saved)
}

/// The registry-backed [`RunValues`].
#[cfg(windows)]
pub struct WindowsRunValues;

/// `HKCU\\…\\Run` through the safe `windows-registry` wrapper (this crate forbids `unsafe`).
#[cfg(windows)]
mod registry {
    use windows_registry::CURRENT_USER;

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

    pub fn read(name: &str) -> Option<String> {
        CURRENT_USER
            .open(RUN_KEY)
            .ok()?
            .get_string(name)
            .ok()
            .map(|command| command.trim_end_matches('\0').to_string())
    }

    pub fn write(name: &str, command: &str) -> bool {
        CURRENT_USER
            .create(RUN_KEY)
            .and_then(|key| key.set_string(name, command))
            .is_ok()
    }

    pub fn delete(name: &str) -> bool {
        // No Run key, or no such value: already gone.
        let Ok(key) = CURRENT_USER.open(RUN_KEY) else {
            return true;
        };
        key.get_string(name).is_err() || key.remove_value(name).is_ok()
    }
}

#[cfg(windows)]
impl RunValues for WindowsRunValues {
    fn read(&self, name: &str) -> Option<String> {
        registry::read(name)
    }
    fn write(&self, name: &str, command: &str) -> bool {
        registry::write(name, command)
    }
    fn delete(&self, name: &str) -> bool {
        registry::delete(name)
    }
}

/// [`reconcile_daemon_autostart`] on the real registry; a no-op elsewhere.
#[cfg_attr(test, allow(dead_code))]
fn reconcile_daemon_autostart_for_os(
    os_enabled: bool,
    saved: Option<&str>,
) -> DaemonAutostartChange {
    #[cfg(windows)]
    {
        reconcile_daemon_autostart(
            os_enabled,
            saved,
            &WindowsRunValues,
            &persist_removed_daemon_autostart,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (os_enabled, saved);
        DaemonAutostartChange::Unchanged
    }
}

/// Whether a login-item answer means Suzaku is registered (`None`: the call failed, so the
/// daemon's entry is left as it is).
fn login_item_registered(result: &Result<LoginItemStatus, String>) -> Option<bool> {
    match result {
        Ok(LoginItemStatus::Enabled | LoginItemStatus::RequiresApproval) => Some(true),
        Ok(
            LoginItemStatus::Disabled | LoginItemStatus::NotFound | LoginItemStatus::Unsupported,
        ) => Some(false),
        Err(_) => None,
    }
}

/// Packaged apps declare a startup task in AppxManifest.xml. A Run-key entry
/// would be virtualized and would point to a version-specific install path.
#[cfg(all(windows, feature = "microsoft-store", not(test)))]
fn store_login_item(request: Option<bool>) -> Result<LoginItemStatus, String> {
    use windows::ApplicationModel::{StartupTask, StartupTaskState as State};

    let task = StartupTask::GetAsync(windows::core::h!("SuzakuStartup"))
        .and_then(|operation| operation.join())
        .map_err(|e| e.to_string())?;
    let status = match request {
        Some(true) => task
            .RequestEnableAsync()
            .and_then(|operation| operation.join()),
        Some(false) => task.Disable().and_then(|_| task.State()),
        None => task.State(),
    }
    .map_err(|e| e.to_string())?;
    match status {
        State::Enabled | State::EnabledByPolicy => Ok(LoginItemStatus::Enabled),
        State::DisabledByUser if request == Some(true) => {
            Err("Enable Suzaku in Windows Settings → Apps → Startup.".into())
        }
        State::DisabledByPolicy if request == Some(true) => {
            Err("Your administrator disabled startup for Suzaku.".into())
        }
        _ => Ok(LoginItemStatus::Disabled),
    }
}

/// Reads the real login-item state off the UI thread and lands it in `slot` as an observed
/// outcome, so [`DesktopState::drain_login_item_job`] can correct a stale Start at Boot
/// preference (the entry was removed in Task Manager, the app moved, a reinstall …).
pub fn observe_login_item(
    start_minimized: bool,
    saved_daemon_autostart: Option<String>,
    slot: JobSlot<LoginItemOutcome>,
    waker: Option<rune::Waker>,
) {
    #[cfg(test)]
    {
        let _ = (start_minimized, saved_daemon_autostart, slot, waker);
    }
    #[cfg(not(test))]
    {
        #[cfg(not(all(windows, feature = "microsoft-store")))]
        let options = login_item_options(start_minimized);
        #[cfg(all(windows, feature = "microsoft-store"))]
        let _ = start_minimized;
        let _ = std::thread::Builder::new()
            .name("suzaku-login-item-status".to_string())
            .spawn(move || {
                #[cfg(all(windows, feature = "microsoft-store"))]
                let status = store_login_item(None).unwrap_or(LoginItemStatus::Unsupported);
                #[cfg(not(all(windows, feature = "microsoft-store")))]
                let status = rune::login_item::status_with(&options);
                let mut outcome = LoginItemOutcome::observed(status);
                // Store packages must leave other installations’ Run keys alone.
                if !crate::MICROSOFT_STORE
                    && let Some(registered) = login_item_registered(&outcome.result)
                {
                    outcome.daemon = reconcile_daemon_autostart_for_os(
                        registered,
                        saved_daemon_autostart.as_deref(),
                    );
                }
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(outcome);
                }
                if let Some(waker) = waker {
                    waker();
                }
            });
    }
}

/// Registers (or removes) the login item off the UI thread — the OS call can block — and lands
/// the outcome in `slot`, waking the app. Tests never touch the host OS.
pub fn sync_login_item(
    enabled: bool,
    start_minimized: bool,
    saved_daemon_autostart: Option<String>,
    slot: JobSlot<LoginItemOutcome>,
    waker: Option<rune::Waker>,
) {
    let options = login_item_options(start_minimized);
    #[cfg(all(windows, feature = "microsoft-store", not(test)))]
    let _ = options;
    let finish = move |result: Result<LoginItemStatus, String>, daemon: DaemonAutostartChange| {
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(LoginItemOutcome {
                requested: enabled,
                result,
                observed: false,
                daemon,
            });
        }
        if let Some(waker) = waker {
            waker();
        }
    };
    #[cfg(test)]
    {
        let _ = (options, saved_daemon_autostart);
        finish(
            Ok(if enabled {
                LoginItemStatus::Enabled
            } else {
                LoginItemStatus::Disabled
            }),
            DaemonAutostartChange::Unchanged,
        );
    }
    #[cfg(not(test))]
    {
        let spawned = std::thread::Builder::new()
            .name("suzaku-login-item".to_string())
            .spawn({
                let finish = finish.clone();
                move || {
                    #[cfg(all(windows, feature = "microsoft-store"))]
                    let result = store_login_item(Some(enabled));
                    #[cfg(not(all(windows, feature = "microsoft-store")))]
                    let result = rune::login_item::set_enabled_with(enabled, &options)
                        .map_err(|e| e.to_string());
                    let daemon = login_item_registered(&result)
                        .filter(|_| !crate::MICROSOFT_STORE)
                        .map(|registered| {
                            reconcile_daemon_autostart_for_os(
                                registered,
                                saved_daemon_autostart.as_deref(),
                            )
                        })
                        .unwrap_or_default();
                    finish(result, daemon);
                }
            });
        if let Err(e) = spawned {
            finish(
                Err(format!("could not start worker ({e})")),
                DaemonAutostartChange::Unchanged,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hiding_to_the_tray_locks_when_lock_on_hide_is_set() {
        let hash =
            crate::app_lock::hash_password("pw-1234", argon2::Params::new(8, 1, 1, None).unwrap())
                .unwrap();
        let mut s = DesktopState::default();
        s.prefs.lock.password_hash = Some(hash);
        s.prefs.lock.lock_on_hide = true;
        s.prefs.keep_running_in_background = true;
        // Hiding (tray is up): locks.
        assert_eq!(close_response(&mut s, true), CloseAction::Hide);
        assert!(s.is_locked());
        // Without the setting, hiding does not lock.
        let mut s = DesktopState::default();
        s.prefs.lock.password_hash = Some("x".into());
        s.prefs.lock.lock_on_hide = false;
        assert_eq!(close_response(&mut s, true), CloseAction::Hide);
        assert!(!s.is_locked());
        // Quitting does not bother to lock.
        let mut s = DesktopState::default();
        s.prefs.lock.password_hash = Some("x".into());
        s.prefs.lock.lock_on_hide = true;
        assert_eq!(close_response(&mut s, false), CloseAction::Quit);
        assert!(!s.is_locked());
    }

    use super::*;

    fn ids_of(menu: &[TrayItem]) -> Vec<Option<(String, Option<bool>)>> {
        menu.iter()
            .map(|item| match item {
                TrayItem::Action { id, .. } => Some((id.clone(), None)),
                TrayItem::Check { id, checked, .. } => Some((id.clone(), Some(*checked))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_tray_menu_reflects_the_preferences() {
        let prefs = DesktopPreferences::default();
        let menu = build_tray_menu(&prefs, false, ServerStatus::default(), None, false);
        assert_eq!(
            menu,
            vec![
                TrayItem::action("open", "Open Suzaku"),
                TrayItem::check("click-through", "Click-Through Overlay", false).enabled(false),
                TrayItem::Separator,
                TrayItem::action("server-status", "Suzaku Server: Not Running").enabled(false),
                TrayItem::check("mobile-lan", "Mobile LAN Access", false).enabled(false),
                TrayItem::action("copy-pairing-link", "Copy Mobile Pairing Link").enabled(false),
                TrayItem::action("pair-mobile", "Pair Mobile Device…"),
                TrayItem::Separator,
                TrayItem::check("start-at-boot", "Start at Boot", false),
                TrayItem::check("start-minimized", "Start Minimized", false),
                TrayItem::check("keep-running", "Keep Running in Background", true),
                TrayItem::Separator,
                TrayItem::action("quit", "Quit Suzaku"),
            ]
        );

        let prefs = DesktopPreferences {
            start_at_boot: true,
            start_minimized: true,
            keep_running_in_background: false,
            ..DesktopPreferences::default()
        };
        let running = ServerStatus {
            reachable: true,
            lan_enabled: true,
            has_pairing_link: true,
            locked: false,
        };
        let menu = build_tray_menu(&prefs, true, running, None, true);
        assert!(
            menu.contains(&TrayItem::action("sync-eagle", "Sync from Another App…")),
            "the tray names no app"
        );
        assert!(
            menu.contains(&TrayItem::check(
                "click-through",
                "Click-Through Overlay",
                true
            )),
            "active click-through item is checked and enabled"
        );
        assert_eq!(
            ids_of(&menu),
            vec![
                Some(("open".into(), None)),
                Some(("click-through".into(), Some(true))),
                Some(("sync-eagle".into(), None)),
                None,
                Some(("server-status".into(), None)),
                Some(("mobile-lan".into(), Some(true))),
                Some(("copy-pairing-link".into(), None)),
                Some(("pair-mobile".into(), None)),
                None,
                Some(("start-at-boot".into(), Some(true))),
                Some(("start-minimized".into(), Some(true))),
                Some(("keep-running".into(), Some(false))),
                None,
                Some(("quit".into(), None)),
            ]
        );
        assert!(
            menu.contains(
                &TrayItem::action("server-status", "Suzaku Server: Running, Mobile Access On")
                    .enabled(false)
            )
        );
        assert!(menu.contains(&TrayItem::action(
            "copy-pairing-link",
            "Copy Mobile Pairing Link"
        )));
    }

    #[test]
    fn the_server_section_only_offers_what_the_server_can_do() {
        let prefs = DesktopPreferences::default();
        let find = |menu: &[TrayItem], wanted: &str| {
            menu.iter()
                .find(|item| match item {
                    TrayItem::Action { id, .. } | TrayItem::Check { id, .. } => id == wanted,
                    _ => false,
                })
                .cloned()
                .expect("item present")
        };
        let local_only = ServerStatus {
            reachable: true,
            lan_enabled: false,
            has_pairing_link: false,
            locked: false,
        };
        let menu = build_tray_menu(&prefs, false, local_only, None, false);
        assert_eq!(
            find(&menu, "server-status"),
            TrayItem::action("server-status", "Suzaku Server: Running").enabled(false)
        );
        assert_eq!(
            find(&menu, "mobile-lan"),
            TrayItem::check("mobile-lan", "Mobile LAN Access", false),
            "LAN access can be turned on once the server answers"
        );
        assert_eq!(
            find(&menu, "copy-pairing-link"),
            TrayItem::action("copy-pairing-link", "Copy Mobile Pairing Link").enabled(false),
            "no link to copy while LAN access is off"
        );
        // A stale link never outlives the server.
        let gone = ServerStatus {
            reachable: false,
            lan_enabled: true,
            has_pairing_link: true,
            locked: false,
        };
        let menu = build_tray_menu(&prefs, false, gone, None, false);
        assert!(matches!(
            find(&menu, "copy-pairing-link"),
            TrayItem::Action { enabled: false, .. }
        ));
        assert!(matches!(
            find(&menu, "mobile-lan"),
            TrayItem::Check { enabled: false, .. }
        ));
        // Password lock disables LAN toggle and pairing link copy in the menu too.
        let locked = ServerStatus {
            reachable: true,
            lan_enabled: true,
            has_pairing_link: true,
            locked: true,
        };
        let menu = build_tray_menu(&prefs, false, locked, None, false);
        assert!(matches!(
            find(&menu, "copy-pairing-link"),
            TrayItem::Action { enabled: false, .. }
        ));
        assert!(matches!(
            find(&menu, "mobile-lan"),
            TrayItem::Check { enabled: false, .. }
        ));
        // Pairing always opens the dialog (or lock screen), which explains a stopped server.
        assert!(matches!(
            find(&menu, "pair-mobile"),
            TrayItem::Action { enabled: true, .. }
        ));
    }

    #[test]
    fn tray_events_map_to_commands() {
        assert_eq!(
            tray_command(&TrayEvent::Activate { token: None }),
            Some(TrayCommand::Open(None))
        );
        assert_eq!(
            tray_command(&TrayEvent::Activate {
                token: Some("tok".into())
            }),
            Some(TrayCommand::Open(Some("tok".into())))
        );
        for (id, command) in [
            ("open", TrayCommand::Open(None)),
            ("click-through", TrayCommand::DisableClickThrough),
            ("sync-eagle", TrayCommand::SyncFromApp),
            ("start-at-boot", TrayCommand::ToggleStartAtBoot),
            ("start-minimized", TrayCommand::ToggleStartMinimized),
            ("keep-running", TrayCommand::ToggleKeepRunning),
            ("mobile-lan", TrayCommand::ToggleMobileLan),
            ("copy-pairing-link", TrayCommand::CopyPairingLink),
            ("pair-mobile", TrayCommand::PairMobile),
            ("quit", TrayCommand::Quit),
        ] {
            assert_eq!(tray_command(&TrayEvent::Menu(id.into())), Some(command));
        }
        assert_eq!(tray_command(&TrayEvent::Menu("bogus".into())), None);
        assert_eq!(
            tray_command(&TrayEvent::Menu("server-status".into())),
            None,
            "the status line does nothing"
        );
    }

    #[test]
    fn the_tray_icon_decodes() {
        let icon = tray_icon().expect("tray icon decodes");
        let mut sizes: Vec<u32> = icon.bitmaps().map(|b| b.width).collect();
        sizes.sort_unstable();
        sizes.dedup();
        for expected in [16, 24, 32, 44, 64] {
            assert!(
                sizes.contains(&expected),
                "expected {expected}px tray icon bitmap in {sizes:?}"
            );
        }
    }

    #[test]
    fn tray_menu_shows_quit_and_install_only_when_unlocked_and_staged() {
        let prefs = DesktopPreferences::default();
        let unlocked = ServerStatus {
            locked: false,
            ..ServerStatus::default()
        };
        let locked = ServerStatus {
            locked: true,
            ..ServerStatus::default()
        };

        let staged = build_tray_menu(&prefs, false, unlocked, Some("0.10.0"), false);
        assert_eq!(
            staged.last(),
            Some(&TrayItem::action(ids::QUIT, "Quit & Install Suzaku 0.10.0"))
        );
        assert_ne!(
            menu_key(&prefs, false, unlocked, Some("0.10.0"), false),
            menu_key(&prefs, false, unlocked, None, false)
        );
        assert_ne!(
            menu_key(&prefs, false, unlocked, None, true),
            menu_key(&prefs, false, unlocked, None, false)
        );

        let staged_locked = build_tray_menu(&prefs, false, locked, Some("0.10.0"), false);
        assert_eq!(
            staged_locked.last(),
            Some(&TrayItem::action(ids::QUIT, "Quit Suzaku"))
        );

        let reverted = build_tray_menu(&prefs, false, unlocked, None, false);
        assert_eq!(
            reverted.last(),
            Some(&TrayItem::action(ids::QUIT, "Quit Suzaku"))
        );
    }

    #[test]
    fn tray_escape_hatch_clears_click_through_even_when_locked_and_on_open() {
        let _guard = crate::window_pin::lock_overlay_state_for_test();
        crate::window_pin::init(false, crate::window_pin::DEFAULT_OPACITY);
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        set_tray_live_for_test(Some(true));
        set_tray_host_live_for_test(Some(true));
        let mut s = DesktopState::default();
        assert!(s.set_click_through(true));
        assert!(s.click_through);
        assert!(crate::window_pin::is_click_through());
        assert!(crate::window_pin::native_pin_state_for_test());

        // Activating the tray icon (TrayCommand::Open) clears click-through and restores pin.
        assert!(apply_state_command(&mut s, &TrayCommand::Open(None)));
        assert!(!s.click_through);
        assert!(!crate::window_pin::is_click_through());
        assert!(!crate::window_pin::native_pin_state_for_test());

        // Even when state thinks click-through is already off, TrayCommand::Open still attempts
        // the native disable unconditionally as a failsafe (H1).
        let _ = crate::window_pin::take_disable_attempts_for_test();
        assert!(!apply_state_command(&mut s, &TrayCommand::Open(None)));
        assert!(
            crate::window_pin::take_disable_attempts_for_test() >= 1,
            "Open must always attempt native click-through disable"
        );

        // Even if the app is password-locked with click-through still flagged, DisableClickThrough
        // is allowed through the lock gate and clears both state and native click-through.
        assert!(s.set_click_through(true));
        s.lock.locked = true;
        assert!(apply_state_command(
            &mut s,
            &TrayCommand::DisableClickThrough
        ));
        assert!(!s.click_through);
        assert!(!crate::window_pin::is_click_through());

        // If native disable fails, the escape hatch stays armed (state + tray item stay active)
        // and a subsequent retry succeeds (H1).
        s.lock.locked = false;
        assert!(s.set_click_through(true));
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Failed("x11 error".into()),
        ));
        assert!(!apply_state_command(
            &mut s,
            &TrayCommand::DisableClickThrough
        ));
        assert!(
            s.click_through,
            "failed disable must keep state.click_through true so the tray item stays enabled"
        );
        assert!(crate::window_pin::is_click_through());
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        assert!(apply_state_command(
            &mut s,
            &TrayCommand::DisableClickThrough
        ));
        assert!(!s.click_through);
        assert!(!crate::window_pin::is_click_through());

        // If the Linux tray host disappears while click-through is active,
        // polling turns click-through off automatically and restores native pin to DESIRED (false).
        assert!(!s.prefs.always_on_top);
        assert!(s.set_click_through(true));
        assert!(crate::window_pin::native_pin_state_for_test());
        set_tray_host_live_for_test(Some(false));
        let _ = poll_click_through_tray_host(&mut s, 5.0);
        assert!(
            !s.click_through,
            "losing the tray host must automatically disable click-through"
        );
        assert!(
            !crate::window_pin::native_pin_state_for_test(),
            "losing tray host must unpin native window when prefs.always_on_top is false"
        );
        let lost_toast = s.status_toast.as_deref().unwrap_or("");
        assert!(
            lost_toast.contains("system tray disappeared") && !lost_toast.contains("tray host"),
            "tray loss notice should use plain 'system tray' wording: {lost_toast}"
        );

        // When prefs.always_on_top == true, losing the tray host clears click-through while
        // preserving the user's pinned preference.
        set_tray_host_live_for_test(Some(true));
        s.set_always_on_top(true);
        assert!(s.set_click_through(true));
        set_tray_host_live_for_test(Some(false));
        let _ = poll_click_through_tray_host(&mut s, 6.0);
        assert!(!s.click_through);
        assert!(
            crate::window_pin::native_pin_state_for_test(),
            "losing tray host must keep native pin on when prefs.always_on_top is true"
        );

        // Pending async enable failure uses shared plain-language copy without StatusNotifier.
        TRAY_HOST_MONITOR.with(|c| {
            let mut m = c.borrow_mut();
            let gen_id = m.generation;
            m.pending_enable = true;
            *m.completed.lock().unwrap() = Some((gen_id, false));
        });
        let _ = poll_click_through_tray_host(&mut s, 7.0);
        let msg = s.status_toast.as_deref().unwrap_or("");
        assert_eq!(msg, TRAY_UNAVAILABLE_FOR_CLICK_THROUGH);
        assert!(
            !msg.contains("StatusNotifier") && !msg.contains("D-Bus"),
            "tray error must omit internal jargon: {msg}"
        );

        // Menu item stays enabled when click-through is on, even while locked.
        let locked = ServerStatus {
            locked: true,
            ..ServerStatus::default()
        };
        let menu = build_tray_menu(&s.prefs, false, locked, None, true);
        assert!(menu.contains(&TrayItem::check(
            ids::CLICK_THROUGH,
            "Click-Through Overlay",
            true
        )));
        set_tray_host_live_for_test(None);
        set_tray_live_for_test(None);
        crate::window_pin::set_apply_override_for_test(None);
    }

    #[test]
    fn stale_host_lost_result_is_ignored_after_new_click_through_session() {
        let _guard = crate::window_pin::lock_overlay_state_for_test();
        crate::window_pin::init(false, crate::window_pin::DEFAULT_OPACITY);
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        set_tray_live_for_test(Some(true));
        set_tray_host_live_for_test(Some(true));

        let mut s = DesktopState::default();
        assert!(s.set_click_through(true));
        let old_gen = TRAY_HOST_MONITOR.with(|c| c.borrow().generation);

        // Start a fresh click-through session (bumps generation).
        assert!(s.set_click_through(false));
        assert!(s.set_click_through(true));
        let new_gen = TRAY_HOST_MONITOR.with(|c| c.borrow().generation);
        assert!(new_gen > old_gen);

        // Deliver a stale "host lost" result tagged with the old generation: must be ignored!
        TRAY_HOST_MONITOR.with(|c| {
            let m = c.borrow();
            *m.completed.lock().unwrap() = Some((old_gen, false));
        });
        let _ = poll_click_through_tray_host(&mut s, 10.0);
        assert!(
            s.click_through,
            "stale host-lost result from an earlier session must not disable the new session"
        );

        // Deliver a current-generation "host lost" result: MUST disable click-through.
        TRAY_HOST_MONITOR.with(|c| {
            let m = c.borrow();
            *m.completed.lock().unwrap() = Some((new_gen, false));
        });
        let _ = poll_click_through_tray_host(&mut s, 12.0);
        assert!(
            !s.click_through,
            "current-generation host-lost result must disable click-through"
        );

        // Drop guard clears `in_flight` even if the probe panics.
        let woke = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let woke_clone = std::sync::Arc::clone(&woke);
        TRAY_HOST_MONITOR.with(|c| {
            let mut m = c.borrow_mut();
            m.in_flight
                .store(false, std::sync::atomic::Ordering::SeqCst);
            assert!(m.spawn_probe_with(
                Some(std::sync::Arc::new(move || {
                    woke_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                })),
                || panic!("simulated tray-host probe panic"),
            ));
        });
        for _ in 0..50 {
            if woke.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(woke.load(std::sync::atomic::Ordering::SeqCst));
        let still_in_flight = TRAY_HOST_MONITOR.with(|c| {
            c.borrow()
                .in_flight
                .load(std::sync::atomic::Ordering::SeqCst)
        });
        assert!(
            !still_in_flight,
            "drop guard must clear in_flight even when the probe panics"
        );

        set_tray_host_live_for_test(None);
        set_tray_live_for_test(None);
        crate::window_pin::set_apply_override_for_test(None);
    }

    #[test]
    fn no_tray_exists_in_tests() {
        assert!(!tray_is_live());
        assert!(
            install_tray(
                &DesktopPreferences::default(),
                false,
                ServerStatus::default(),
                None,
                false,
            )
            .is_err()
        );
        // Without a tray, syncing the menu is a no-op.
        sync_tray_menu(
            &DesktopPreferences::default(),
            true,
            ServerStatus::default(),
            None,
            false,
        );
        assert!(!tray_is_live());
    }

    #[test]
    fn the_login_item_carries_minimized_only_when_asked() {
        let plain = login_item_options(false);
        assert_eq!(plain.app_id_override(), Some("Suzaku"));
        assert_eq!(plain.display_name_override(), Some("Suzaku"));
        assert!(plain.launch_args().is_empty());
        let hidden = login_item_options(true);
        assert_eq!(hidden.app_id_override(), Some("Suzaku"));
        assert_eq!(hidden.launch_args(), ["--minimized".to_string()]);
    }

    #[test]
    fn login_item_outcomes_set_the_real_state_and_explain_failures() {
        let ok = LoginItemOutcome {
            requested: true,
            result: Ok(LoginItemStatus::Enabled),
            observed: false,
            daemon: DaemonAutostartChange::Unchanged,
        };
        assert_eq!(ok.effective_enabled(), Some(true));
        assert_eq!(ok.note(), None);
        let off = LoginItemOutcome {
            requested: false,
            result: Ok(LoginItemStatus::Disabled),
            observed: false,
            daemon: DaemonAutostartChange::Unchanged,
        };
        assert_eq!(off.effective_enabled(), Some(false));
        assert_eq!(off.note(), None);
        let approval = LoginItemOutcome {
            requested: true,
            result: Ok(LoginItemStatus::RequiresApproval),
            observed: false,
            daemon: DaemonAutostartChange::Unchanged,
        };
        assert_eq!(approval.effective_enabled(), Some(true));
        assert!(approval.note().unwrap().contains("approval"));
        let unsupported = LoginItemOutcome {
            requested: true,
            result: Ok(LoginItemStatus::Unsupported),
            observed: false,
            daemon: DaemonAutostartChange::Unchanged,
        };
        assert_eq!(unsupported.effective_enabled(), Some(false));
        assert!(unsupported.note().is_some());
        let failed = LoginItemOutcome {
            requested: true,
            result: Err("denied".into()),
            observed: false,
            daemon: DaemonAutostartChange::Unchanged,
        };
        assert_eq!(failed.effective_enabled(), Some(false));
        assert!(failed.note().unwrap().contains("denied"));
        let failed_off = LoginItemOutcome {
            requested: false,
            result: Err("io".into()),
            observed: false,
            daemon: DaemonAutostartChange::Unchanged,
        };
        assert_eq!(
            failed_off.effective_enabled(),
            Some(true),
            "still registered"
        );

        // An observation at startup corrects the preference but never raises a note.
        for status in [
            LoginItemStatus::NotFound,
            LoginItemStatus::Unsupported,
            LoginItemStatus::RequiresApproval,
            LoginItemStatus::Enabled,
            LoginItemStatus::Disabled,
        ] {
            assert_eq!(
                LoginItemOutcome::observed(status).note(),
                None,
                "{status:?}"
            );
        }
        assert_eq!(
            LoginItemOutcome::observed(LoginItemStatus::NotFound).effective_enabled(),
            Some(false)
        );
        assert_eq!(
            LoginItemOutcome::observed(LoginItemStatus::RequiresApproval).effective_enabled(),
            Some(true)
        );
    }

    /// An in-memory `HKCU\\…\\Run`.
    #[derive(Default)]
    struct FakeRun(std::cell::RefCell<std::collections::BTreeMap<String, String>>);

    impl RunValues for FakeRun {
        fn read(&self, name: &str) -> Option<String> {
            self.0.borrow().get(name).cloned()
        }
        fn write(&self, name: &str, command: &str) -> bool {
            self.0.borrow_mut().insert(name.into(), command.into());
            true
        }
        fn delete(&self, name: &str) -> bool {
            self.0.borrow_mut().remove(name);
            true
        }
    }

    #[test]
    fn start_at_boot_removes_the_daemons_entry_and_turning_it_off_writes_it_back_exactly() {
        let daemon = r#""C:\Program Files\Suzaku\suzakud.exe" --tray"#;
        let run = FakeRun::default();
        run.write("SuzakuServer", daemon);
        run.write("PhoenixServer", "legacy");
        run.write("Other", "x");

        // Registered: both daemon entries go, the command is remembered.
        let change = reconcile_daemon_autostart(true, None, &run, &|_| true);
        // Both registered names are remembered, each to come back under its own name.
        let both = format!("SuzakuServer\t{daemon}\nPhoenixServer\tlegacy");
        assert_eq!(
            change,
            DaemonAutostartChange::Removed {
                command: both.clone()
            }
        );
        assert_eq!(run.read("SuzakuServer"), None);
        assert_eq!(run.read("PhoenixServer"), None);
        assert_eq!(
            run.read("Other").as_deref(),
            Some("x"),
            "nothing else is touched"
        );

        // The startup reconcile finds nothing more to do while it stays registered.
        assert_eq!(
            reconcile_daemon_autostart(true, Some(&both), &run, &|_| true),
            DaemonAutostartChange::Unchanged
        );

        // Turned off (or never took effect): the entries come back as they were, arguments
        // included.
        assert_eq!(
            reconcile_daemon_autostart(false, Some(&both), &run, &|_| true),
            DaemonAutostartChange::Restored
        );
        assert_eq!(run.read("SuzakuServer").as_deref(), Some(daemon));
        assert_eq!(run.read("PhoenixServer").as_deref(), Some("legacy"));
        // And it is not written again on the next reconcile.
        assert_eq!(
            reconcile_daemon_autostart(false, None, &run, &|_| true),
            DaemonAutostartChange::Unchanged
        );
    }

    #[test]
    fn a_legacy_entry_is_written_back_under_its_own_name() {
        let legacy = r#""C:\Phoenix\phoenixd.exe""#;
        let run = FakeRun::default();
        run.write("PhoenixServer", legacy);
        let remembered = match reconcile_daemon_autostart(true, None, &run, &|_| true) {
            DaemonAutostartChange::Removed { command } => command,
            other => panic!("expected Removed, got {other:?}"),
        };
        assert_eq!(run.read("PhoenixServer"), None);
        assert_eq!(
            reconcile_daemon_autostart(false, Some(&remembered), &run, &|_| true),
            DaemonAutostartChange::Restored
        );
        assert_eq!(run.read("PhoenixServer").as_deref(), Some(legacy));
        assert_eq!(
            run.read("SuzakuServer"),
            None,
            "a legacy value is not renamed behind the user's back"
        );
        // What older builds stored (the bare command) still restores as the current name.
        let run = FakeRun::default();
        assert_eq!(
            reconcile_daemon_autostart(false, Some("bare"), &run, &|_| true),
            DaemonAutostartChange::Restored
        );
        assert_eq!(run.read("SuzakuServer").as_deref(), Some("bare"));
    }

    #[test]
    fn the_command_is_saved_before_the_entry_is_deleted_and_a_failed_save_keeps_it() {
        let daemon = r#""C:\Suzaku\suzakud.exe" --tray"#;
        let run = FakeRun::default();
        run.write("SuzakuServer", daemon);
        let saved_while_present = std::cell::Cell::new(None);
        let change = reconcile_daemon_autostart(true, None, &run, &|saved| {
            saved_while_present.set(Some(run.read("SuzakuServer").is_some()));
            assert_eq!(saved, daemon);
            true
        });
        assert_eq!(
            saved_while_present.get(),
            Some(true),
            "persisted while the registry value still exists"
        );
        assert_eq!(
            change,
            DaemonAutostartChange::Removed {
                command: daemon.into()
            }
        );
        assert_eq!(run.read("SuzakuServer"), None);

        // The preferences cannot be written: nothing is removed, nothing is lost.
        let run = FakeRun::default();
        run.write("SuzakuServer", daemon);
        assert_eq!(
            reconcile_daemon_autostart(true, None, &run, &|_| false),
            DaemonAutostartChange::Unchanged
        );
        assert_eq!(run.read("SuzakuServer").as_deref(), Some(daemon));
    }

    #[test]
    fn an_entry_nobody_removed_is_never_invented_or_overwritten() {
        let run = FakeRun::default();
        // Off, nothing saved: nothing is written.
        assert_eq!(
            reconcile_daemon_autostart(false, None, &run, &|_| true),
            DaemonAutostartChange::Unchanged
        );
        assert_eq!(run.read("SuzakuServer"), None);
        // The user re-enabled the daemon's own entry while Start at Boot was on and then turned
        // it off: their entry stays as it is, and the saved command is simply dropped.
        run.write("SuzakuServer", "mine");
        assert_eq!(
            reconcile_daemon_autostart(false, Some("old"), &run, &|_| true),
            DaemonAutostartChange::Restored
        );
        assert_eq!(run.read("SuzakuServer").as_deref(), Some("mine"));
    }

    #[test]
    fn a_failed_login_item_call_leaves_the_daemons_entry_alone() {
        assert_eq!(login_item_registered(&Err("denied".into())), None);
        assert_eq!(
            login_item_registered(&Ok(LoginItemStatus::Enabled)),
            Some(true)
        );
        assert_eq!(
            login_item_registered(&Ok(LoginItemStatus::NotFound)),
            Some(false)
        );
    }

    #[test]
    fn closing_hides_to_the_tray_only_with_keep_running_and_a_tray() {
        assert!(hides_on_close(true, true));
        assert!(!hides_on_close(false, true), "keep running off: quit");
        assert!(
            !hides_on_close(true, false),
            "no tray to come back from: quit"
        );
        assert!(!hides_on_close(false, false));
    }

    #[test]
    fn start_minimized_needs_a_window_system_and_a_request() {
        assert!(!starts_minimized(true, true, true), "never headless");
        assert!(starts_minimized(false, true, false));
        assert!(starts_minimized(false, false, true));
        assert!(!starts_minimized(false, false, false));
        assert!(cli_wants_minimized(&["suzaku", "--minimized"]));
        assert!(cli_wants_minimized(&["suzaku", "--hidden"]));
        assert!(!cli_wants_minimized(&["suzaku", "--db", "x.db"]));
    }
}
