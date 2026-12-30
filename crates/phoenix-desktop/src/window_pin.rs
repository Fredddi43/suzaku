//! Always on Top, persisted window opacity, and transient click-through overlay for the main window.
//!
//! Rune hands the main window's [`rune::WindowHandle`] to `App::on_window` every time the native
//! window is created (at launch, and again after a hidden-to-tray window is recreated). The
//! handle is kept here so toolbar, View menu, shortcut, and tray handlers can update window
//! stacking, whole-window opacity (`0.2..=1.0`), and pointer pass-through.
//!
//! Platform notes:
//! - Windows: `handle.set_click_through` (so winit tracks `IGNORE_CURSOR_EVENT`) paired with
//!   `WS_EX_LAYERED` + `SetLayeredWindowAttributes(LWA_ALPHA)` + `WS_EX_TRANSPARENT` and an
//!   idempotent [`reconcile`] pass after Always on Top, fullscreen, and maximize/restore changes.
//! - macOS: `NSWindow.alphaValue` + `NSWindow.ignoresMouseEvents`.
//! - Linux X11: `_NET_WM_WINDOW_OPACITY` (`CARDINAL`) + X11 SHAPE input region over a reusable
//!   `x11rb` connection, checking every request with `.check()` and calling `conn.sync()` before
//!   reporting success.
//! - Linux Wayland: compositors ignore client-requested window opacity and always-on-top; overlay
//!   controls are disabled and calls report unsupported cleanly without trapping pointer input.
//!
//! Click-through is intentionally never persisted and resets to `false` whenever the native
//! window is recreated or enters fullscreen.

use std::cell::RefCell;
#[cfg(not(test))]
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

/// Minimum allowed main-window opacity (20% so the window stays visible).
pub const MIN_OPACITY: f32 = 0.2;
/// Maximum allowed main-window opacity (100% fully opaque).
pub const MAX_OPACITY: f32 = 1.0;
/// Default main-window opacity.
pub const DEFAULT_OPACITY: f32 = 1.0;
/// Keyboard and View menu step size (10%).
pub const OPACITY_STEP: f32 = 0.1;

const SUPPORT_UNKNOWN: u8 = 0;
const SUPPORT_SUPPORTED: u8 = 1;
const SUPPORT_UNSUPPORTED: u8 = 2;

/// What the user chose for Always on Top (the saved preference), readable from `on_window`.
#[cfg(not(test))]
static DESIRED: AtomicBool = AtomicBool::new(false);
/// Persisted desired opacity (`0.2..=1.0`) stored as `f32::to_bits()`.
#[cfg(not(test))]
static DESIRED_OPACITY_BITS: AtomicU32 = AtomicU32::new(DEFAULT_OPACITY.to_bits());
/// Non-persisted runtime click-through overlay state.
#[cfg(not(test))]
static CLICK_THROUGH: AtomicBool = AtomicBool::new(false);
/// Whether the live windowing backend supports overlay opacity and click-through.
#[cfg(not(test))]
static OVERLAY_SUPPORT: AtomicU8 = AtomicU8::new(SUPPORT_UNKNOWN);
/// Set when a winit style change (pin, fullscreen, focus, overlay) needs a deferred reconcile wake.
#[cfg(not(test))]
static RECONCILE_WAKE: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The main window's handle, set on the UI thread by [`on_window`].
    static HANDLE: RefCell<Option<rune::WindowHandle>> = const { RefCell::new(None) };
    /// Reusable X11 connection so requests are synced rather than dropped with a closed socket.
    #[cfg(target_os = "linux")]
    static X11_CONN: RefCell<Option<x11rb::rust_connection::RustConnection>> = const { RefCell::new(None) };
    /// Thread-local mirror of `DESIRED` in tests so parallel tests never race on overlay state.
    #[cfg(test)]
    static DESIRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(test)]
    static DESIRED_OPACITY_BITS: std::cell::Cell<u32> = const { std::cell::Cell::new(DEFAULT_OPACITY.to_bits()) };
    #[cfg(test)]
    static CLICK_THROUGH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(test)]
    static OVERLAY_SUPPORT: std::cell::Cell<u8> = const { std::cell::Cell::new(SUPPORT_UNKNOWN) };
    #[cfg(test)]
    static RECONCILE_WAKE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Optional test override to simulate native backend outcomes (e.g. Wayland unsupported or failure).
    #[cfg(test)]
    static TEST_APPLY_OVERRIDE: RefCell<Option<OverlayApplyResult>> = const { RefCell::new(None) };
    /// Optional test override for [`overlay_supported`].
    #[cfg(test)]
    static TEST_SUPPORT_OVERRIDE: RefCell<Option<bool>> = const { RefCell::new(None) };
    /// Count of native disable attempts observed on this test thread.
    #[cfg(test)]
    static TEST_DISABLE_ATTEMPTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Last effective always-on-top pin state applied on this test thread.
    #[cfg(test)]
    static TEST_NATIVE_PIN_STATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn desired_load() -> bool {
    #[cfg(test)]
    {
        DESIRED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        DESIRED.load(Ordering::SeqCst)
    }
}

fn desired_store(value: bool) {
    #[cfg(test)]
    DESIRED.with(|c| c.set(value));
    #[cfg(not(test))]
    DESIRED.store(value, Ordering::SeqCst);
}

fn desired_opacity_bits_load() -> u32 {
    #[cfg(test)]
    {
        DESIRED_OPACITY_BITS.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        DESIRED_OPACITY_BITS.load(Ordering::SeqCst)
    }
}

fn desired_opacity_bits_store(bits: u32) {
    #[cfg(test)]
    DESIRED_OPACITY_BITS.with(|c| c.set(bits));
    #[cfg(not(test))]
    DESIRED_OPACITY_BITS.store(bits, Ordering::SeqCst);
}

fn click_through_load() -> bool {
    #[cfg(test)]
    {
        CLICK_THROUGH.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        CLICK_THROUGH.load(Ordering::SeqCst)
    }
}

fn click_through_store(value: bool) {
    #[cfg(test)]
    CLICK_THROUGH.with(|c| c.set(value));
    #[cfg(not(test))]
    CLICK_THROUGH.store(value, Ordering::SeqCst);
}

fn overlay_support_load() -> u8 {
    #[cfg(test)]
    {
        OVERLAY_SUPPORT.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        OVERLAY_SUPPORT.load(Ordering::SeqCst)
    }
}

fn overlay_support_store(value: u8) {
    #[cfg(test)]
    OVERLAY_SUPPORT.with(|c| c.set(value));
    #[cfg(not(test))]
    OVERLAY_SUPPORT.store(value, Ordering::SeqCst);
}

fn reconcile_wake_store(value: bool) {
    #[cfg(test)]
    RECONCILE_WAKE.with(|c| c.set(value));
    #[cfg(not(test))]
    RECONCILE_WAKE.store(value, Ordering::SeqCst);
}

fn reconcile_wake_swap(value: bool) -> bool {
    #[cfg(test)]
    {
        RECONCILE_WAKE.with(|c| c.replace(value))
    }
    #[cfg(not(test))]
    {
        RECONCILE_WAKE.swap(value, Ordering::SeqCst)
    }
}

/// Outcome of applying native window opacity or click-through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayApplyResult {
    /// Applied to the live native window.
    Applied,
    /// No native window exists yet (headless, minimized-to-tray, or unit test).
    PendingWindow,
    /// The active windowing system does not support this overlay control (e.g. Wayland).
    Unsupported(&'static str),
    /// The native windowing API returned an error.
    Failed(String),
}

impl OverlayApplyResult {
    /// Whether an opacity update may be persisted (live apply succeeded, or queued before window creation).
    pub fn is_accepted_for_opacity(&self) -> bool {
        matches!(self, Self::Applied | Self::PendingWindow)
    }
}

/// Clamps a requested window opacity to [`MIN_OPACITY`]..=[`MAX_OPACITY`]. Non-finite values
/// fall back to [`DEFAULT_OPACITY`].
pub fn clamp_opacity(opacity: f32) -> f32 {
    if opacity.is_finite() {
        opacity.clamp(MIN_OPACITY, MAX_OPACITY)
    } else {
        DEFAULT_OPACITY
    }
}

/// Converts a normalized opacity (`0.2..=1.0`) to an X11 `_NET_WM_WINDOW_OPACITY` `CARDINAL`.
#[cfg(any(target_os = "linux", test))]
pub fn opacity_to_x11_cardinal(opacity: f32) -> u32 {
    let clamped = clamp_opacity(opacity);
    (f64::from(clamped) * f64::from(u32::MAX))
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}

/// Whether the active windowing backend supports window opacity and click-through controls.
/// Returns `false` once a Wayland (or otherwise unsupported) main window is detected.
pub fn overlay_supported() -> bool {
    #[cfg(test)]
    if let Some(supported) = TEST_SUPPORT_OVERRIDE.with(|slot| *slot.borrow()) {
        return supported;
    }
    overlay_support_load() != SUPPORT_UNSUPPORTED
}

/// Effective window opacity shown in UI readouts: `1.0` when the active platform ignores client
/// window opacity (e.g. Wayland), otherwise the clamped saved preference.
pub fn effective_opacity(saved: f32) -> f32 {
    if overlay_supported() {
        clamp_opacity(saved)
    } else {
        DEFAULT_OPACITY
    }
}

/// Current desired main-window opacity (`0.2..=1.0`).
pub fn desired_opacity() -> f32 {
    clamp_opacity(f32::from_bits(desired_opacity_bits_load()))
}

/// Whether runtime mouse click-through is currently active.
pub fn is_click_through() -> bool {
    click_through_load()
}

/// Whether the native window should currently be pinned always-on-top: either the user's saved
/// Always on Top preference is enabled, or transient click-through overlay mode is active.
pub fn effective_always_on_top() -> bool {
    desired_load() || click_through_load()
}

/// Applies the derived effective always-on-top state (`DESIRED || CLICK_THROUGH`) to the live
/// native window and fullscreen helper without mutating the user's saved `DESIRED` preference.
pub fn sync_always_on_top() {
    let pin = effective_always_on_top();
    #[cfg(test)]
    TEST_NATIVE_PIN_STATE.with(|c| c.set(pin));
    phoenix_media::win_fullscreen::set_keep_topmost(pin);
    HANDLE.with(|slot| {
        if let Some(handle) = slot.borrow().as_ref() {
            handle.set_always_on_top(pin);
        }
    });
}

/// Requests a short deferred wake in `on_poll` so [`reconcile`] runs after queued winit style diffs.
fn schedule_reconcile_wake() {
    reconcile_wake_store(true);
}

/// Takes and clears the pending reconcile wake request (called from `main::on_poll`).
pub fn take_reconcile_wake() -> bool {
    reconcile_wake_swap(false)
}

/// Seeds the wanted state from the saved preferences before the window exists.
/// Click-through is never restored across restarts and always starts `false`.
pub fn init(always_on_top: bool, window_opacity: f32) {
    desired_store(always_on_top);
    desired_opacity_bits_store(clamp_opacity(window_opacity).to_bits());
    click_through_store(false);
    overlay_support_store(SUPPORT_UNKNOWN);
    #[cfg(test)]
    TEST_NATIVE_PIN_STATE.with(|c| c.set(always_on_top));
}

fn reset_click_through_for_window_recreate() {
    click_through_store(false);
    sync_always_on_top();
}

/// `App::on_window`: remember the new native window, probe overlay support, re-apply always-on-top
/// and saved opacity when supported, and reset transient click-through to `false` so a recreated
/// window never traps pointer input.
pub fn on_window(handle: &rune::WindowHandle) {
    HANDLE.with(|slot| *slot.borrow_mut() = Some(handle.clone()));
    reset_click_through_for_window_recreate();
    let supported = probe_handle_overlay_support(handle);
    overlay_support_store(if supported {
        SUPPORT_SUPPORTED
    } else {
        SUPPORT_UNSUPPORTED
    });
    if supported {
        let opacity = desired_opacity();
        if opacity < MAX_OPACITY - f32::EPSILON {
            let _ = apply_native_overlay(handle, opacity, false);
        }
        schedule_reconcile_wake();
    }
}

/// Return to the main window from a detached viewer, even when hidden to the tray.
pub fn focus_library() {
    HANDLE.with(|slot| {
        if let Some(handle) = slot.borrow().as_ref() {
            handle.show();
            handle.focus();
        }
    });
}

/// The raw `HWND` of the main window (`0` off Windows or before it exists).
fn main_hwnd() -> isize {
    use rune::raw_window_handle::RawWindowHandle;
    HANDLE.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|handle| {
                handle
                    .with_raw_handle(|raw| match raw.as_raw() {
                        RawWindowHandle::Win32(win32) => win32.hwnd.get(),
                        _ => 0,
                    })
                    .ok()
            })
            .unwrap_or(0)
    })
}

/// The one way the main window enters or leaves native fullscreen (a grep test keeps every other
/// caller off `Tx::set_full_screen`). Entering clears click-through so fullscreen never drops
/// pointer input, and makes the window topmost over the monitor so a topmost third-party taskbar
/// or dock cannot stay on top of it; leaving gives that back unless Always on Top is wanted and
/// cancels the delayed steps of an enter that is still running.
pub fn set_full_screen(tx: &mut rune::Tx, on: bool) {
    if on && click_through_load() {
        let _ = apply_click_through(false);
    }
    tx.set_full_screen(on);
    let keep = effective_always_on_top();
    if on {
        phoenix_media::win_fullscreen::schedule_enforce_fullscreen(main_hwnd(), keep);
    } else {
        phoenix_media::win_fullscreen::schedule_release_fullscreen(main_hwnd(), keep);
    }
    schedule_reconcile_wake();
}

/// Fullscreen of the detached viewer's own window: plain OS fullscreen, no stacking tweaks.
pub fn set_detached_full_screen(tx: &mut rune::Tx, on: bool) {
    tx.set_full_screen(on);
}

/// The main window was activated or deactivated (see `fullscreen_focus_changed`).
pub fn window_focus_changed(focused: bool) {
    phoenix_media::win_fullscreen::fullscreen_focus_changed(focused);
    if desired_opacity() < MAX_OPACITY - f32::EPSILON || is_click_through() {
        schedule_reconcile_wake();
    }
}

/// Sets the wanted Always on Top state and applies the effective pin state to the live window,
/// if there is one.
pub fn apply(on: bool) {
    desired_store(on);
    // A window that is fullscreen right now must follow the change on its next Alt-Tab.
    sync_always_on_top();
    if desired_opacity() < MAX_OPACITY - f32::EPSILON || is_click_through() {
        schedule_reconcile_wake();
    }
}

/// Idempotently reconciles native window overlay styles after queued winit transitions
/// (Always on Top, fullscreen, maximize/restore). Cheap no-op when styles already match or off Windows.
pub fn reconcile() {
    #[cfg(target_os = "windows")]
    {
        let opacity = desired_opacity();
        let click_through = is_click_through();
        if opacity >= MAX_OPACITY - f32::EPSILON && !click_through {
            return;
        }
        let hwnd = main_hwnd();
        if hwnd != 0 {
            let _ =
                phoenix_media::win_overlay::reconcile_window_overlay(hwnd, opacity, click_through);
        }
    }
}

/// Updates the desired main-window opacity (`0.2..=1.0`) and applies it to the live window.
pub fn apply_opacity(opacity: f32) -> OverlayApplyResult {
    let clamped = clamp_opacity(opacity);
    #[cfg(test)]
    if let Some(result) = TEST_APPLY_OVERRIDE.with(|slot| slot.borrow().clone()) {
        if result.is_accepted_for_opacity() {
            desired_opacity_bits_store(clamped.to_bits());
        }
        return result;
    }

    if !overlay_supported() {
        return OverlayApplyResult::Unsupported(
            "Window opacity and click-through overlay are not supported on Wayland",
        );
    }

    let click_through = is_click_through();
    let result = HANDLE.with(|slot| match slot.borrow().as_ref() {
        Some(handle) => apply_native_overlay(handle, clamped, click_through),
        None => OverlayApplyResult::PendingWindow,
    });
    if result.is_accepted_for_opacity() {
        desired_opacity_bits_store(clamped.to_bits());
        if matches!(result, OverlayApplyResult::Applied) {
            schedule_reconcile_wake();
        }
    }
    result
}

/// Enables or disables runtime mouse click-through on the main window.
///
/// - Turning click-through **on** requires a live native window (`OverlayApplyResult::Applied`);
///   `PendingWindow`, `Unsupported`, and `Failed` all refuse activation without setting the flag.
/// - Turning click-through **off** ALWAYS attempts the native disable call unconditionally and
///   only clears `CLICK_THROUGH` when the native disable does not fail, keeping escape hatches
///   armed if a transient OS/X11 error occurs.
pub fn apply_click_through(on: bool) -> OverlayApplyResult {
    #[cfg(test)]
    if !on {
        TEST_DISABLE_ATTEMPTS.with(|c| c.set(c.get() + 1));
    }

    #[cfg(test)]
    if let Some(result) = TEST_APPLY_OVERRIDE.with(|slot| slot.borrow().clone()) {
        if !on {
            if !matches!(result, OverlayApplyResult::Failed(_)) {
                click_through_store(false);
                sync_always_on_top();
            }
        } else if matches!(result, OverlayApplyResult::Applied) {
            click_through_store(true);
            sync_always_on_top();
        } else {
            click_through_store(false);
            sync_always_on_top();
        }
        return result;
    }

    if !on {
        let opacity = desired_opacity();
        let result = HANDLE.with(|slot| match slot.borrow().as_ref() {
            Some(handle) => apply_native_overlay(handle, opacity, false),
            None => OverlayApplyResult::PendingWindow,
        });
        if !matches!(result, OverlayApplyResult::Failed(_)) {
            click_through_store(false);
            sync_always_on_top();
            if matches!(result, OverlayApplyResult::Applied) {
                schedule_reconcile_wake();
            }
        }
        return result;
    }

    if !overlay_supported() {
        click_through_store(false);
        sync_always_on_top();
        return OverlayApplyResult::Unsupported(
            "Window opacity and click-through overlay are not supported on Wayland",
        );
    }

    let opacity = desired_opacity();
    let result = HANDLE.with(|slot| match slot.borrow().as_ref() {
        Some(handle) => apply_native_overlay(handle, opacity, true),
        None => OverlayApplyResult::PendingWindow,
    });
    if matches!(result, OverlayApplyResult::Applied) {
        click_through_store(true);
        sync_always_on_top();
        schedule_reconcile_wake();
    } else {
        click_through_store(false);
        sync_always_on_top();
    }
    result
}

/// Test hook: overrides the native overlay result on the current thread.
#[cfg(test)]
pub fn set_apply_override_for_test(result: Option<OverlayApplyResult>) {
    TEST_APPLY_OVERRIDE.with(|slot| *slot.borrow_mut() = result);
}

/// Test hook: overrides [`overlay_supported`] on the current thread.
#[cfg(test)]
pub fn set_overlay_supported_for_test(supported: Option<bool>) {
    TEST_SUPPORT_OVERRIDE.with(|slot| *slot.borrow_mut() = supported);
}

/// Test hook: resets and returns the count of native click-through disable attempts on this thread.
#[cfg(test)]
pub fn take_disable_attempts_for_test() -> u32 {
    TEST_DISABLE_ATTEMPTS.with(|c| c.replace(0))
}

/// Test hook: returns the last effective always-on-top pin state applied on this test thread.
#[cfg(test)]
pub fn native_pin_state_for_test() -> bool {
    TEST_NATIVE_PIN_STATE.with(std::cell::Cell::get)
}

/// Test hook: simulates native window recreation (same reset path as [`on_window`]).
#[cfg(test)]
pub fn simulate_window_recreate_for_test() {
    reset_click_through_for_window_recreate();
}

/// Serializes unit tests that mutate the process-wide `DESIRED` / `CLICK_THROUGH` atomics so
/// parallel test threads never step on each other's overlay state.
#[cfg(test)]
pub fn lock_overlay_state_for_test() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn probe_handle_overlay_support(handle: &rune::WindowHandle) -> bool {
    use rune::raw_window_handle::RawWindowHandle;
    handle
        .with_raw_handle(|raw| match raw.as_raw() {
            #[cfg(target_os = "windows")]
            RawWindowHandle::Win32(_) => true,
            #[cfg(target_os = "macos")]
            RawWindowHandle::AppKit(_) => true,
            #[cfg(target_os = "linux")]
            RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_) => true,
            _ => false,
        })
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn apply_native_overlay(
    handle: &rune::WindowHandle,
    opacity: f32,
    click_through: bool,
) -> OverlayApplyResult {
    use rune::raw_window_handle::RawWindowHandle;
    let hwnd = match handle.with_raw_handle(|raw| match raw.as_raw() {
        RawWindowHandle::Win32(win32) => Ok(win32.hwnd.get()),
        _ => Err("Window opacity and click-through overlay require a Win32 window"),
    }) {
        Ok(Ok(hwnd)) => hwnd,
        Ok(Err(msg)) => return OverlayApplyResult::Unsupported(msg),
        Err(_) => return OverlayApplyResult::PendingWindow,
    };

    // Let Rune/winit track `IGNORE_CURSOR_EVENT` directly so `WindowFlags::apply_diff` preserves
    // `WS_EX_TRANSPARENT` across Always on Top, maximize/restore, and focus transitions.
    if let Err(err) = handle.set_click_through(click_through) {
        return OverlayApplyResult::Failed(err);
    }

    match phoenix_media::win_overlay::apply_window_overlay(hwnd, opacity, click_through) {
        Ok(()) => OverlayApplyResult::Applied,
        Err(err) => {
            if click_through {
                let _ = handle.set_click_through(false);
            }
            OverlayApplyResult::Failed(err)
        }
    }
}

#[cfg(target_os = "macos")]
fn apply_native_overlay(
    handle: &rune::WindowHandle,
    opacity: f32,
    click_through: bool,
) -> OverlayApplyResult {
    use rune::raw_window_handle::RawWindowHandle;

    match handle.with_raw_handle(|raw| match raw.as_raw() {
        RawWindowHandle::AppKit(appkit) => {
            match phoenix_media::macos_overlay::apply_ns_view_overlay(
                appkit.ns_view.as_ptr() as usize,
                opacity,
                click_through,
            ) {
                Ok(()) => OverlayApplyResult::Applied,
                Err(err) => OverlayApplyResult::Failed(err),
            }
        }
        _ => OverlayApplyResult::Unsupported(
            "Window opacity and click-through overlay require an AppKit window",
        ),
    }) {
        Ok(res) => res,
        Err(_) => OverlayApplyResult::PendingWindow,
    }
}

#[cfg(target_os = "linux")]
fn apply_native_overlay(
    handle: &rune::WindowHandle,
    opacity: f32,
    click_through: bool,
) -> OverlayApplyResult {
    use rune::raw_window_handle::RawWindowHandle;

    match handle.with_raw_handle(|raw| match raw.as_raw() {
        RawWindowHandle::Wayland(_) => {
            overlay_support_store(SUPPORT_UNSUPPORTED);
            OverlayApplyResult::Unsupported(
                "Window opacity and click-through overlay are not supported on Wayland",
            )
        }
        RawWindowHandle::Xlib(xlib) => {
            apply_x11_overlay(xlib.window as u32, opacity, click_through)
        }
        RawWindowHandle::Xcb(xcb) => apply_x11_overlay(xcb.window.get(), opacity, click_through),
        _ => {
            overlay_support_store(SUPPORT_UNSUPPORTED);
            OverlayApplyResult::Unsupported(
                "Window opacity and click-through overlay are only supported on X11 on Linux",
            )
        }
    }) {
        Ok(res) => res,
        Err(_) => OverlayApplyResult::PendingWindow,
    }
}

#[cfg(target_os = "linux")]
fn apply_x11_overlay(window: u32, opacity: f32, click_through: bool) -> OverlayApplyResult {
    use x11rb::rust_connection::RustConnection;

    X11_CONN.with(|slot| {
        if slot.borrow().is_none() {
            match RustConnection::connect(None) {
                Ok((conn, _screen_num)) => *slot.borrow_mut() = Some(conn),
                Err(err) => {
                    return OverlayApplyResult::Failed(format!(
                        "could not connect to X11 display: {err}"
                    ));
                }
            }
        }
        let result = {
            let borrow = slot.borrow();
            let conn = borrow.as_ref().expect("connection initialized above");
            apply_x11_overlay_on_conn(conn, window, opacity, click_through)
        };
        if matches!(result, OverlayApplyResult::Failed(_)) {
            // Drop a potentially broken X11 socket so the next attempt reconnects cleanly.
            *slot.borrow_mut() = None;
        }
        result
    })
}

#[cfg(target_os = "linux")]
fn apply_x11_overlay_on_conn(
    conn: &impl x11rb::connection::Connection,
    window: u32,
    opacity: f32,
    click_through: bool,
) -> OverlayApplyResult {
    use x11rb::protocol::shape;
    use x11rb::protocol::xproto::{AtomEnum, ClipOrdering, ConnectionExt, PropMode};
    use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

    let opacity_atom = match conn
        .intern_atom(false, b"_NET_WM_WINDOW_OPACITY")
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.reply())
    {
        Ok(reply) => reply.atom,
        Err(err) => {
            return OverlayApplyResult::Failed(format!(
                "failed to intern _NET_WM_WINDOW_OPACITY: {err}"
            ));
        }
    };

    let prop_res = if opacity >= MAX_OPACITY - f32::EPSILON {
        conn.delete_property(window, opacity_atom)
    } else {
        let cardinal = opacity_to_x11_cardinal(opacity);
        conn.change_property32(
            PropMode::REPLACE,
            window,
            opacity_atom,
            AtomEnum::CARDINAL,
            &[cardinal],
        )
    };
    if let Err(err) = prop_res
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.check())
    {
        return OverlayApplyResult::Failed(format!("failed to update X11 window opacity: {err}"));
    }

    let shape_available = shape::query_version(conn)
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.reply())
        .is_ok();
    if click_through {
        if !shape_available {
            let _ = conn.sync();
            return OverlayApplyResult::Unsupported(
                "Click-through overlay requires the X11 SHAPE extension",
            );
        }
        if let Err(err) = shape::rectangles(
            conn,
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        )
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.check())
        {
            return OverlayApplyResult::Failed(format!(
                "failed to set empty X11 input shape: {err}"
            ));
        }
    } else if shape_available
        && let Err(err) = shape::mask(
            conn,
            shape::SO::SET,
            shape::SK::INPUT,
            window,
            0,
            0,
            x11rb::NONE,
        )
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.check())
    {
        return OverlayApplyResult::Failed(format!("failed to restore X11 input shape: {err}"));
    }

    if let Err(err) = conn.sync() {
        return OverlayApplyResult::Failed(format!("failed to sync X11 overlay update: {err}"));
    }
    OverlayApplyResult::Applied
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn apply_native_overlay(
    _handle: &rune::WindowHandle,
    _opacity: f32,
    _click_through: bool,
) -> OverlayApplyResult {
    OverlayApplyResult::Unsupported(
        "Window opacity and click-through overlay are not supported on this platform",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every main-window fullscreen change goes through [`set_full_screen`], so none can skip
    /// the topmost release; the detached viewer has its own wrapper.
    #[test]
    fn nothing_but_this_module_calls_set_full_screen_on_the_tx() {
        fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        sources(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        assert!(
            files
                .iter()
                .any(|p| p.components().any(|c| c.as_os_str() == "library")),
            "recurses"
        );
        for path in files {
            if path.file_name().and_then(|n| n.to_str()) == Some("window_pin.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (n, line) in text.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") || code.starts_with("rt.") {
                    continue;
                }
                assert!(
                    !code.contains("tx.set_full_screen(")
                        && !code.contains("tx.toggle_full_screen("),
                    "{}:{} bypasses window_pin::set_full_screen",
                    path.display(),
                    n + 1
                );
            }
        }
    }

    #[test]
    fn the_wanted_state_follows_apply_even_without_a_window() {
        let _guard = lock_overlay_state_for_test();
        init(false, DEFAULT_OPACITY);
        assert!(!desired_load());
        apply(true);
        assert!(desired_load());
        apply(false);
        assert!(!desired_load());
    }

    #[test]
    fn opacity_clamps_to_safe_bounds_and_converts_for_x11() {
        assert!((clamp_opacity(0.0) - MIN_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(-5.0) - MIN_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(0.65) - 0.65).abs() < f32::EPSILON);
        assert!((clamp_opacity(1.5) - MAX_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(f32::NAN) - DEFAULT_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(f32::INFINITY) - DEFAULT_OPACITY).abs() < f32::EPSILON);

        assert_eq!(opacity_to_x11_cardinal(1.0), u32::MAX);
        assert_eq!(
            opacity_to_x11_cardinal(0.5),
            (f64::from(u32::MAX) * 0.5).round() as u32
        );
        assert_eq!(
            opacity_to_x11_cardinal(0.0),
            (f64::from(u32::MAX) * f64::from(MIN_OPACITY)).round() as u32
        );
    }

    #[test]
    fn pending_window_refuses_click_through_and_failed_disable_keeps_flag_armed() {
        let _guard = lock_overlay_state_for_test();
        set_apply_override_for_test(None);
        set_overlay_supported_for_test(None);
        init(true, 0.05);
        assert!((desired_opacity() - MIN_OPACITY).abs() < f32::EPSILON);
        assert!(!is_click_through(), "init never restores click-through");

        assert_eq!(apply_opacity(0.75), OverlayApplyResult::PendingWindow);
        assert!((desired_opacity() - 0.75).abs() < f32::EPSILON);

        // Without a live native window, PendingWindow must refuse enabling click-through (L1).
        assert_eq!(apply_click_through(true), OverlayApplyResult::PendingWindow);
        assert!(
            !is_click_through(),
            "PendingWindow must not mark click-through active"
        );

        // With a live window (Applied), click-through turns on.
        set_apply_override_for_test(Some(OverlayApplyResult::Applied));
        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        assert!(is_click_through());

        // If native disable fails, CLICK_THROUGH stays true so escape hatches stay armed (H1).
        set_apply_override_for_test(Some(OverlayApplyResult::Failed("X11 sync error".into())));
        assert!(matches!(
            apply_click_through(false),
            OverlayApplyResult::Failed(_)
        ));
        assert!(
            is_click_through(),
            "failed disable must leave CLICK_THROUGH armed for retry"
        );

        // Unsupported platform never enables click-through or mutates desired opacity.
        set_apply_override_for_test(Some(OverlayApplyResult::Unsupported("Wayland")));
        assert_eq!(
            apply_click_through(false),
            OverlayApplyResult::Unsupported("Wayland")
        );
        assert!(!is_click_through());
        assert_eq!(
            apply_click_through(true),
            OverlayApplyResult::Unsupported("Wayland")
        );
        assert!(
            !is_click_through(),
            "unsupported platform must not enable click-through"
        );
        assert_eq!(
            apply_opacity(0.5),
            OverlayApplyResult::Unsupported("Wayland")
        );
        assert!(
            (desired_opacity() - 0.75).abs() < f32::EPSILON,
            "unsupported platform leaves desired opacity unchanged"
        );

        // Entering fullscreen clears click-through automatically.
        set_apply_override_for_test(Some(OverlayApplyResult::Applied));
        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        assert!(is_click_through());
        let mut rt = rune::Runtime::new(
            (),
            |_: &(), _: &mut rune::Cx<()>| rune::el().key("fs-test"),
            (100.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        rt.update(|_, tx| set_full_screen(tx, true));
        assert!(
            !is_click_through(),
            "entering fullscreen resets click-through"
        );

        set_overlay_supported_for_test(Some(false));
        assert!(!overlay_supported());
        assert!((effective_opacity(0.4) - DEFAULT_OPACITY).abs() < f32::EPSILON);
        set_overlay_supported_for_test(None);
        set_apply_override_for_test(None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_overlay_syncs_opacity_and_input_shape_and_reports_invalid_window_errors() {
        use std::process::{Command, Stdio};
        use x11rb::connection::Connection;
        use x11rb::protocol::shape;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, CreateWindowAux, WindowClass};
        use x11rb::rust_connection::RustConnection;

        if !std::path::Path::new("/usr/bin/Xvfb").exists() {
            return;
        }
        // Pick a high display number derived from PID to avoid colliding with real displays.
        let display_num = 100 + (std::process::id() % 400);
        let display = format!(":{display_num}");
        let Ok(xvfb) = Command::new("/usr/bin/Xvfb")
            .args([&display, "-screen", "0", "320x240x24", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };

        // Wait briefly for Xvfb socket to become connectable.
        let mut connected = None;
        for _ in 0..40 {
            if let Ok(pair) = RustConnection::connect(Some(&display)) {
                connected = Some(pair);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        struct KillGuard(std::process::Child);
        impl Drop for KillGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _guard = KillGuard(xvfb);

        let Some((conn, screen_num)) = connected else {
            return;
        };
        let screen = &conn.setup().roots[screen_num];
        let win = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            screen.root,
            0,
            0,
            200,
            150,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();

        // Enable opacity 50% + click-through and verify synced server state.
        assert_eq!(
            apply_x11_overlay_on_conn(&conn, win, 0.5, true),
            OverlayApplyResult::Applied
        );
        let atom = conn
            .intern_atom(false, b"_NET_WM_WINDOW_OPACITY")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let prop = conn
            .get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1)
            .unwrap()
            .reply()
            .unwrap();
        let stored = prop.value32().and_then(|mut it| it.next());
        assert_eq!(stored, Some(opacity_to_x11_cardinal(0.5)));

        let input_rects = shape::get_rectangles(&conn, win, shape::SK::INPUT)
            .unwrap()
            .reply()
            .unwrap();
        assert!(
            input_rects.rectangles.is_empty(),
            "click-through sets empty input shape"
        );

        // Disable click-through + restore 100% opacity; verify synced reset.
        assert_eq!(
            apply_x11_overlay_on_conn(&conn, win, 1.0, false),
            OverlayApplyResult::Applied
        );
        let prop_after = conn
            .get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1)
            .unwrap()
            .reply()
            .unwrap();
        assert!(
            prop_after.value.is_empty(),
            "100% opacity removes _NET_WM_WINDOW_OPACITY property"
        );
        let restored_rects = shape::get_rectangles(&conn, win, shape::SK::INPUT)
            .unwrap()
            .reply()
            .unwrap();
        assert!(
            !restored_rects.rectangles.is_empty(),
            "disabling click-through restores full input region"
        );

        // An invalid X11 window id must report Failed (proving .check() catches X11 errors).
        let bad = apply_x11_overlay_on_conn(&conn, 0x00FF_FFFF, 0.5, false);
        assert!(
            matches!(bad, OverlayApplyResult::Failed(_)),
            "expected Failed for invalid X11 window, got {bad:?}"
        );
    }

    #[test]
    fn click_through_pins_transiently_and_restores_desired_on_every_exit_path() {
        let _guard = lock_overlay_state_for_test();
        set_apply_override_for_test(Some(OverlayApplyResult::Applied));
        set_overlay_supported_for_test(Some(true));

        // 1. Saved always_on_top == false: enabling click-through pins natively without changing DESIRED.
        init(false, DEFAULT_OPACITY);
        assert!(!desired_load());
        assert!(!effective_always_on_top());
        assert!(!native_pin_state_for_test());

        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        assert!(!desired_load(), "DESIRED stays false");
        assert!(is_click_through());
        assert!(effective_always_on_top());
        assert!(native_pin_state_for_test());

        // Direct disable restores native pin to DESIRED (false).
        assert_eq!(apply_click_through(false), OverlayApplyResult::Applied);
        assert!(!is_click_through());
        assert!(!effective_always_on_top());
        assert!(!native_pin_state_for_test());

        // Fullscreen entry clears click-through and restores native pin to DESIRED (false).
        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        assert!(native_pin_state_for_test());
        let mut rt = rune::Runtime::new(
            (),
            |_: &(), _: &mut rune::Cx<()>| rune::el().key("fs-pin-test"),
            (100.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        rt.update(|_, tx| set_full_screen(tx, true));
        assert!(!is_click_through());
        assert!(!effective_always_on_top());
        assert!(!native_pin_state_for_test());

        // Window recreation clears click-through and restores native pin to DESIRED (false).
        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        assert!(native_pin_state_for_test());
        simulate_window_recreate_for_test();
        assert!(!is_click_through());
        assert!(!effective_always_on_top());
        assert!(!native_pin_state_for_test());

        // 2. Saved always_on_top == true: exiting click-through via any path keeps window pinned.
        apply(true);
        assert!(desired_load());
        assert!(native_pin_state_for_test());
        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        assert!(native_pin_state_for_test());

        assert_eq!(apply_click_through(false), OverlayApplyResult::Applied);
        assert!(!is_click_through());
        assert!(effective_always_on_top());
        assert!(native_pin_state_for_test());

        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        rt.update(|_, tx| set_full_screen(tx, true));
        assert!(!is_click_through());
        assert!(effective_always_on_top());
        assert!(native_pin_state_for_test());

        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        simulate_window_recreate_for_test();
        assert!(!is_click_through());
        assert!(effective_always_on_top());
        assert!(native_pin_state_for_test());

        // Failed disable keeps click-through and native pin armed until retry succeeds.
        apply(false);
        assert!(!native_pin_state_for_test());
        assert_eq!(apply_click_through(true), OverlayApplyResult::Applied);
        assert!(native_pin_state_for_test());
        set_apply_override_for_test(Some(OverlayApplyResult::Failed("x11 sync".into())));
        assert!(matches!(
            apply_click_through(false),
            OverlayApplyResult::Failed(_)
        ));
        assert!(is_click_through());
        assert!(effective_always_on_top());
        assert!(native_pin_state_for_test());
        set_apply_override_for_test(Some(OverlayApplyResult::Applied));
        assert_eq!(apply_click_through(false), OverlayApplyResult::Applied);
        assert!(!is_click_through());
        assert!(!native_pin_state_for_test());

        set_overlay_supported_for_test(None);
        set_apply_override_for_test(None);
    }
}
