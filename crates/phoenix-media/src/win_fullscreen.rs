//! True taskbar-free borderless fullscreen helper for Windows 10/11.
//!
//! Works around two problems with `winit` + `CustomFrame` on Windows:
//! 1. When entering borderless fullscreen from a maximized window, `winit` strips
//!    `WS_OVERLAPPEDWINDOW` but leaves `WS_MAXIMIZE` set, causing Windows Explorer to treat the
//!    window as maximized and keep the taskbar visible over the bottom of the screen.
//! 2. Rune cloaks the HWND (`DWMWA_CLOAK = 1`) during the transition, so `SetWindowPos` /
//!    `MarkFullscreenWindow` can be ignored by Explorer while cloaked.
//!
//! A third-party taskbar or dock (a topmost window) additionally stays above an ordinary
//! window until the window is activated again: it only hides when the foreground window covers
//! its monitor, and a fullscreen window that was never (re)activated after the resize does not.
//! So entering fullscreen also finds the window by process (not by "is it the foreground
//! window right now": during the transition it is not, and the old code then did nothing),
//! makes it topmost over the whole monitor rect and re-activates it, which is what the
//! switch-away-and-back round trip did by hand. Leaving fullscreen drops the topmost level
//! again unless Always on Top is wanted.
//!
//! The topmost level lasts only while the window is active: when it loses activation (Alt-Tab to
//! another app) it drops back to the normal level so that app is not hidden underneath, and it
//! is taken again on re-activation. Every call names the HWND of the window that asked for
//! fullscreen (never "the largest window of the process"), and a generation counter lets a later
//! enter or leave cancel the delayed steps of an earlier one.
//!
//! Not verified on a device: this module only compiles (and is clippy-checked) for the Windows
//! target from Linux.

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod imp {
    use std::mem::size_of;
    use std::sync::Mutex;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{GetLastError, HWND, SetLastError};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::System::Threading::{
        AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GWL_STYLE, GetForegroundWindow, GetWindowLongPtrW,
        GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow,
        SetWindowLongPtrW, SetWindowPos, WS_BORDER, WS_CAPTION, WS_DLGFRAME, WS_MAXIMIZE,
        WS_THICKFRAME,
    };

    /// What the module knows about the window that is (or was last) fullscreen.
    #[derive(Clone, Copy)]
    struct Fs {
        hwnd: isize,
        /// Bumped by every enter and leave: a delayed step only runs if it is still current.
        generation: u64,
        /// The window is meant to be fullscreen right now.
        active: bool,
        /// Always on Top is wanted: never drop the topmost level.
        keep_topmost: bool,
    }

    static STATE: Mutex<Fs> = Mutex::new(Fs {
        hwnd: 0,
        generation: 0,
        active: false,
        keep_topmost: false,
    });

    fn state() -> std::sync::MutexGuard<'static, Fs> {
        STATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn hwnd_of(raw: isize) -> Option<HWND> {
        if raw == 0 {
            return None;
        }
        let hwnd = raw as HWND;
        // SAFETY: `IsWindow` and `GetWindowThreadProcessId` only inspect the handle value.
        unsafe {
            if IsWindow(hwnd) == 0 {
                return None;
            }
            let mut pid: u32 = 0;
            let tid = GetWindowThreadProcessId(hwnd, &mut pid);
            if tid == 0 || pid != GetCurrentProcessId() {
                return None;
            }
        }
        Some(hwnd)
    }

    /// Brings `hwnd` to the foreground even when Windows' foreground lock would refuse a plain
    /// `SetForegroundWindow` from a background thread: the thread is attached to the current
    /// foreground window's input queue for the call.
    fn activate(hwnd: HWND) {
        // SAFETY: Win32 calls on `hwnd` (ours) and on the current foreground window's thread id.
        unsafe {
            let foreground = GetForegroundWindow();
            let current = GetCurrentThreadId();
            let other = if foreground.is_null() {
                0
            } else {
                GetWindowThreadProcessId(foreground, std::ptr::null_mut())
            };
            let attached =
                other != 0 && other != current && AttachThreadInput(current, other, 1) != 0;
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
            if attached {
                AttachThreadInput(current, other, 0);
            }
        }
    }

    /// Strips `WS_MAXIMIZE` + frame styles and covers the whole monitor at the topmost level.
    fn cover_monitor(hwnd: HWND) {
        // SAFETY: `hwnd` is a live window of this process (validated by the caller).
        unsafe {
            SetLastError(0);
            let raw_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            if raw_style == 0 && GetLastError() != 0 {
                return;
            }
            let style = raw_style as u32;
            let stripped =
                style & !(WS_MAXIMIZE | WS_CAPTION | WS_THICKFRAME | WS_BORDER | WS_DLGFRAME);
            if stripped != style {
                SetWindowLongPtrW(hwnd, GWL_STYLE, stripped as isize);
            }
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if monitor.is_null() {
                return;
            }
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return;
            }
            let r = info.rcMonitor;
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }
    }

    fn set_level(hwnd: HWND, topmost: bool) {
        // SAFETY: `hwnd` is a live window of this process (validated by the caller).
        unsafe {
            SetWindowPos(
                hwnd,
                if topmost {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// One delayed enter step, only while `generation` is still the current one.
    fn enforce_step(generation: u64) {
        let fs = *state();
        if !fs.active || fs.generation != generation {
            return;
        }
        let Some(hwnd) = hwnd_of(fs.hwnd) else {
            return;
        };
        cover_monitor(hwnd);
        activate(hwnd);
    }

    pub fn enter(hwnd: isize, keep_topmost: bool) {
        let generation = {
            let mut fs = state();
            fs.generation += 1;
            fs.hwnd = hwnd;
            fs.active = true;
            fs.keep_topmost = keep_topmost;
            fs.generation
        };
        let _ = std::thread::Builder::new()
            .name("suzaku-win-fs".into())
            .spawn(move || {
                // Rune cloaks the window while it transitions: wait for that to lift, then again
                // once the window has settled.
                for wait in [70, 120, 250] {
                    std::thread::sleep(Duration::from_millis(wait));
                    enforce_step(generation);
                }
            });
    }

    pub fn leave(hwnd: isize, keep_topmost: bool) {
        let generation = {
            let mut fs = state();
            fs.generation += 1;
            fs.active = false;
            fs.hwnd = hwnd;
            fs.keep_topmost = keep_topmost;
            fs.generation
        };
        let _ = std::thread::Builder::new()
            .name("suzaku-win-fs-release".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(90));
                let fs = *state();
                if fs.generation != generation || fs.keep_topmost {
                    return;
                }
                if let Some(hwnd) = hwnd_of(fs.hwnd) {
                    set_level(hwnd, false);
                }
            });
    }

    /// Always on Top was switched on or off while a window may be fullscreen.
    pub fn set_keep_topmost(keep_topmost: bool) {
        state().keep_topmost = keep_topmost;
    }

    /// The window was activated or deactivated: while fullscreen it is topmost only when active.
    pub fn focus_changed(focused: bool) {
        let fs = *state();
        if !fs.active || fs.keep_topmost {
            return;
        }
        let Some(hwnd) = hwnd_of(fs.hwnd) else {
            return;
        };
        if focused {
            cover_monitor(hwnd);
        } else {
            set_level(hwnd, false);
        }
    }
}

/// Ensures Windows 10/11 hides the taskbar (including a topmost third-party one) over the
/// borderless fullscreen window `hwnd` (a raw `HWND` value). `keep_topmost` is the Always on Top
/// choice. No-op on other platforms.
pub fn schedule_enforce_fullscreen(hwnd: isize, keep_topmost: bool) {
    #[cfg(target_os = "windows")]
    imp::enter(hwnd, keep_topmost);
    #[cfg(not(target_os = "windows"))]
    let _ = (hwnd, keep_topmost);
}

/// Undoes the fullscreen stacking of `hwnd` after leaving fullscreen, and cancels the delayed
/// steps of an enter that has not finished. No-op on other platforms.
pub fn schedule_release_fullscreen(hwnd: isize, keep_topmost: bool) {
    #[cfg(target_os = "windows")]
    imp::leave(hwnd, keep_topmost);
    #[cfg(not(target_os = "windows"))]
    let _ = (hwnd, keep_topmost);
}

/// The fullscreen window was activated (`true`) or deactivated: it is topmost only while active,
/// so Alt-Tab to another app is not hidden under it. No-op unless a window is fullscreen.
pub fn fullscreen_focus_changed(focused: bool) {
    #[cfg(target_os = "windows")]
    imp::focus_changed(focused);
    #[cfg(not(target_os = "windows"))]
    let _ = focused;
}

/// The Always on Top choice changed: a fullscreen window that is active keeps (or stops
/// keeping) the topmost level across Alt-Tab accordingly. No-op on other platforms.
pub fn set_keep_topmost(keep_topmost: bool) {
    #[cfg(target_os = "windows")]
    imp::set_keep_topmost(keep_topmost);
    #[cfg(not(target_os = "windows"))]
    let _ = keep_topmost;
}
