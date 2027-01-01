//! Native Windows system-tray integration for `phoenixd` (direct Win32 FFI, no extra crates).
//!
//! On Windows the daemon runs without a console window and lives in the notification area: a
//! hidden window owns the tray icon, and its menu launches the desktop app, toggles mobile LAN
//! access, copies the mobile pairing link, toggles "Start with Windows" and asks the HTTP server
//! to shut down.
//! On macOS and Linux `suzakud` stays free of GUI dependencies: there is no daemon tray icon
//! (the Suzaku desktop app's own cross-platform tray carries the server status, the LAN toggle
//! and the pairing link instead), so [`start`] and [`attach_parent_console`] are no-ops. The
//! per-user single-instance lock works everywhere: a named mutex on Windows, an advisory lock on
//! `<user data dir>/suzakud-instance.lock` elsewhere. Callers need no `cfg` of their own.

use std::path::Path;
#[cfg(any(windows, test))]
use std::path::PathBuf;
use std::sync::Arc;

use crate::server::ServerControl;

/// File names of the desktop app next to `phoenixd`, preferred first: `suzaku`, then the
/// pre-rebrand `phoenix-desktop` so an install that still ships the old binary keeps launching.
#[cfg(any(windows, test))]
const DESKTOP_EXE_NAMES: [&str; 2] = if cfg!(windows) {
    ["suzaku.exe", "phoenix-desktop.exe"]
} else {
    ["suzaku", "phoenix-desktop"]
};

/// The first of `names` that exists as a file in `dir`.
#[cfg(any(windows, test))]
fn find_desktop_exe(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

/// What the tray menu acts on.
pub struct TrayActions {
    /// Runs when the user picks "Quit Suzaku Server".
    pub on_quit: Box<dyn Fn() + Send + 'static>,
    /// LAN toggle and pairing link.
    pub server: Arc<ServerControl>,
}

/// Handle to the running tray thread. [`TrayHandle::stop`] removes the icon and joins the thread.
pub struct TrayHandle {
    inner: imp::Inner,
}

/// Lightweight thread-safe handle for showing or hiding the running daemon tray icon dynamically
/// (e.g., hiding it while Suzaku Desktop owns a visible tray icon, and showing it as soon as
/// Desktop exits or cannot register a tray icon).
#[derive(Clone)]
pub struct TrayVisibility {
    inner: imp::Visibility,
}

impl TrayVisibility {
    /// Requests that the daemon tray icon be visible (`true`) or hidden (`false`).
    pub fn set_visible(&self, visible: bool) {
        imp::set_visible(&self.inner, visible);
    }
}

impl TrayHandle {
    /// Returns a cloneable visibility controller for this tray handle.
    pub fn visibility(&self) -> TrayVisibility {
        TrayVisibility {
            inner: imp::visibility(&self.inner),
        }
    }

    /// Removes the tray icon and waits for the tray thread to finish.
    pub fn stop(self) {
        imp::stop(self.inner);
    }
}

/// Attaches to the console of the launching shell (Windows GUI-subsystem builds only), so
/// `--help`, `--version` and `--foreground` output still shows up in PowerShell/cmd. No-op elsewhere.
pub fn attach_parent_console() {
    imp::attach_parent_console();
}

/// Takes the per-user single-instance lock for the background server. Returns `false` when
/// another background instance already holds it (the caller should exit quietly). Fails open
/// (`true`) when the lock cannot be created at all.
pub fn acquire_single_instance() -> bool {
    imp::acquire_single_instance()
}

/// File name of the per-user single-instance lock off Windows (inside the user data dir).
#[cfg(any(not(windows), test))]
const INSTANCE_LOCK_FILE: &str = "suzakud-instance.lock";

/// Outcome of [`try_instance_lock`].
#[cfg(any(not(windows), test))]
enum InstanceLock {
    /// This process now holds the lock for as long as the file stays open.
    Held(std::fs::File),
    /// Another process holds it.
    Busy,
    /// The lock file could not be created or locked (read-only dir, no locking support).
    Unavailable,
}

/// Takes an advisory, non-blocking lock on `<dir>/suzakud-instance.lock`. The OS drops it when
/// the process exits, so a crashed daemon never leaves a stale lock behind.
#[cfg(any(not(windows), test))]
fn try_instance_lock(dir: &Path) -> InstanceLock {
    if std::fs::create_dir_all(dir).is_err() {
        return InstanceLock::Unavailable;
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(INSTANCE_LOCK_FILE))
    else {
        return InstanceLock::Unavailable;
    };
    match file.try_lock() {
        Ok(()) => InstanceLock::Held(file),
        Err(std::fs::TryLockError::WouldBlock) => InstanceLock::Busy,
        Err(std::fs::TryLockError::Error(_)) => InstanceLock::Unavailable,
    }
}

/// Starts the tray icon on its own thread. Returns `None` off Windows or if the tray window
/// could not be created.
pub fn start(actions: TrayActions) -> Option<TrayHandle> {
    start_with_visibility(actions, true)
}

/// Starts the tray thread on Windows with explicit initial visibility (`initially_visible`).
/// When `false`, the hidden tray window stays ready and only adds its notification icon once
/// [`TrayVisibility::set_visible(true)`] is called. Returns `None` off Windows or on failure.
pub fn start_with_visibility(actions: TrayActions, initially_visible: bool) -> Option<TrayHandle> {
    imp::start(actions, initially_visible).map(|inner| TrayHandle { inner })
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use std::sync::OnceLock;

    use super::{InstanceLock, TrayActions, try_instance_lock};

    pub struct Inner;

    #[derive(Clone)]
    pub struct Visibility;

    pub fn attach_parent_console() {}

    /// The held lock file, kept open for the life of the process.
    static INSTANCE: OnceLock<std::fs::File> = OnceLock::new();

    pub fn acquire_single_instance() -> bool {
        if INSTANCE.get().is_some() {
            return true;
        }
        // Per user, like the Windows `Local\` mutex: the user data dir, not the (possibly
        // per-library) runtime dir.
        let Some(dir) = phoenix_db::layout::user_dir() else {
            return true;
        };
        match try_instance_lock(&dir) {
            InstanceLock::Held(file) => {
                let _ = INSTANCE.set(file);
                true
            }
            InstanceLock::Busy => false,
            // Could not create the lock: fail open rather than refuse to start.
            InstanceLock::Unavailable => true,
        }
    }

    pub fn start(_actions: TrayActions, _initially_visible: bool) -> Option<Inner> {
        None
    }

    pub fn visibility(_inner: &Inner) -> Visibility {
        Visibility
    }

    pub fn set_visible(_vis: &Visibility, _visible: bool) {}

    pub fn stop(_inner: Inner) {}
}

#[cfg(target_os = "windows")]
mod imp {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use super::TrayActions;
    use crate::server::ServerControl;

    type Hwnd = isize;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: Point,
    }

    type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        wnd_proc: Option<WndProc>,
        cls_extra: i32,
        wnd_extra: i32,
        instance: isize,
        icon: isize,
        cursor: isize,
        background: isize,
        menu_name: *const u16,
        class_name: *const u16,
    }

    /// `NOTIFYICONDATAW` (Vista+ layout, 976 bytes on 64-bit Windows).
    #[repr(C)]
    struct NotifyIconData {
        cb_size: u32,
        hwnd: Hwnd,
        id: u32,
        flags: u32,
        callback_message: u32,
        icon: isize,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        info: [u16; 256],
        timeout_or_version: u32,
        info_title: [u16; 64],
        info_flags: u32,
        guid: [u8; 16],
        balloon_icon: isize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
        fn GlobalLock(handle: isize) -> *mut c_void;
        fn GlobalUnlock(handle: isize) -> i32;
        fn GlobalFree(handle: isize) -> isize;
        fn GetLastError() -> u32;
        fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> isize;
        fn GetModuleHandleW(name: *const u16) -> isize;
        fn GetStdHandle(which: u32) -> isize;
        fn SetStdHandle(which: u32, handle: isize) -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            attributes: *const c_void,
            disposition: u32,
            flags: u32,
            template: isize,
        ) -> isize;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassW(class: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Hwnd,
            menu: isize,
            instance: isize,
            param: *const c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn PostQuitMessage(code: i32);
        fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn RegisterWindowMessageW(name: *const u16) -> u32;
        fn LoadImageW(
            instance: isize,
            name: *const u16,
            kind: u32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> isize;
        fn LoadIconW(instance: isize, name: *const u16) -> isize;
        fn GetSystemMetrics(index: i32) -> i32;
        fn CreatePopupMenu() -> isize;
        fn AppendMenuW(menu: isize, flags: u32, id: usize, text: *const u16) -> i32;
        fn TrackPopupMenu(
            menu: isize,
            flags: u32,
            x: i32,
            y: i32,
            reserved: i32,
            hwnd: Hwnd,
            rect: *const c_void,
        ) -> i32;
        fn DestroyMenu(menu: isize) -> i32;
        fn GetCursorPos(point: *mut Point) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn OpenClipboard(hwnd: Hwnd) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, handle: isize) -> isize;
        fn SetTimer(hwnd: Hwnd, id: usize, elapse_ms: u32, func: *const c_void) -> usize;
        fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(message: u32, data: *const NotifyIconData) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            key: isize,
            sub_key: *const u16,
            options: u32,
            sam: u32,
            out: *mut isize,
        ) -> i32;
        fn RegCreateKeyExW(
            key: isize,
            sub_key: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            sam: u32,
            attributes: *const c_void,
            out: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            key: isize,
            name: *const u16,
            reserved: *const u32,
            kind: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            key: isize,
            name: *const u16,
            reserved: u32,
            kind: u32,
            data: *const u8,
            len: u32,
        ) -> i32;
        fn RegDeleteValueW(key: isize, name: *const u16) -> i32;
        fn RegCloseKey(key: isize) -> i32;
    }

    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x3;
    const OPEN_EXISTING: u32 = 3;

    const WM_NULL: u32 = 0x0000;
    const WM_DESTROY: u32 = 0x0002;
    const WM_CLOSE: u32 = 0x0010;
    const WM_CONTEXTMENU: u32 = 0x007B;
    const WM_TIMER: u32 = 0x0113;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_TRAYICON: u32 = 0x8000 + 1;
    const WM_SET_TRAY_VISIBLE: u32 = 0x8000 + 2;
    const TIMER_RETRY_ADD: usize = 1;
    const RETRY_ADD_MS: u32 = 2000;

    const NIM_ADD: u32 = 0;
    const NIM_DELETE: u32 = 2;
    const NIF_MESSAGE: u32 = 0x1;
    const NIF_ICON: u32 = 0x2;
    const NIF_TIP: u32 = 0x4;
    const TRAY_ICON_ID: u32 = 1;

    const IMAGE_ICON: u32 = 1;
    const IDI_APPLICATION: usize = 32512;
    const SM_CXSMICON: i32 = 49;
    const SM_CYSMICON: i32 = 50;
    /// Resource id of the icon embedded by `build.rs` (`1 ICON ...`).
    const ICON_RESOURCE_ID: usize = 1;

    const MF_STRING: u32 = 0x0;
    const MF_GRAYED: u32 = 0x1;
    const MF_CHECKED: u32 = 0x8;
    const MF_SEPARATOR: u32 = 0x800;
    const TPM_RIGHTBUTTON: u32 = 0x2;
    const TPM_BOTTOMALIGN: u32 = 0x20;
    const TPM_RETURNCMD: u32 = 0x100;

    const CMD_OPEN: usize = 1;
    const CMD_LAN: usize = 2;
    const CMD_AUTOSTART: usize = 3;
    const CMD_QUIT: usize = 4;
    const CMD_COPY_PAIRING: usize = 5;

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    /// Registry value name of the "Start with Windows" entry.
    const RUN_VALUE: &str = super::AUTOSTART_VALUE;
    /// Pre-rebrand value name: still read as "enabled", and removed whenever the setting is
    /// toggled so only the Suzaku entry remains.
    const LEGACY_RUN_VALUE: &str = super::LEGACY_AUTOSTART_VALUE;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const MUTEX_NAME: &str = "Local\\SuzakuServerSingleInstance";
    const CLASS_NAME: &str = "SuzakuServerTrayWindow";
    const TOOLTIP: &str = "Suzaku Server";

    struct TrayState {
        server: Arc<ServerControl>,
        on_quit: Box<dyn Fn() + Send + 'static>,
        icon: isize,
        taskbar_created: u32,
        live_hwnd: Arc<Mutex<Option<Hwnd>>>,
        visible: bool,
        icon_added: bool,
    }

    thread_local! {
        /// Owned by the tray thread; the window procedure runs on the same thread. Never hold a
        /// borrow across a call that pumps messages (`TrackPopupMenu`), or nested messages panic.
        static STATE: RefCell<Option<TrayState>> = const { RefCell::new(None) };
    }

    pub struct Inner {
        live_hwnd: Arc<Mutex<Option<Hwnd>>>,
        thread: JoinHandle<()>,
    }

    #[derive(Clone)]
    pub struct Visibility {
        live_hwnd: Arc<Mutex<Option<Hwnd>>>,
    }

    pub fn visibility(inner: &Inner) -> Visibility {
        Visibility {
            live_hwnd: Arc::clone(&inner.live_hwnd),
        }
    }

    pub fn set_visible(vis: &Visibility, visible: bool) {
        let guard = vis.live_hwnd.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hwnd) = *guard {
            // SAFETY: holding `live_hwnd` guarantees `WM_DESTROY` cannot finish destroying or
            // recycling `hwnd` while this non-blocking `PostMessageW` executes.
            unsafe {
                PostMessageW(hwnd, WM_SET_TRAY_VISIBLE, usize::from(visible), 0);
            }
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn attach_parent_console() {
        // SAFETY: plain Win32 calls with valid arguments; handles opened here are intentionally
        // kept for the process lifetime as its standard handles.
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return;
            }
            // A GUI-subsystem process starts with null standard handles unless they were
            // redirected. Only fill the missing ones so `> file` / pipes keep working.
            bind_std_handle(STD_INPUT_HANDLE, "CONIN$");
            bind_std_handle(STD_OUTPUT_HANDLE, "CONOUT$");
            bind_std_handle(STD_ERROR_HANDLE, "CONOUT$");
        }
    }

    /// # Safety
    /// Must only be called with a standard-handle id and a console device name.
    unsafe fn bind_std_handle(which: u32, device: &str) {
        // SAFETY: documented Win32 calls; `name` outlives the `CreateFileW` call.
        unsafe {
            let current = GetStdHandle(which);
            if current != 0 && current != -1 {
                return;
            }
            let name = wide(device);
            let handle = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                0,
            );
            if handle != -1 && handle != 0 {
                SetStdHandle(which, handle);
            }
        }
    }

    pub fn acquire_single_instance() -> bool {
        let name = wide(MUTEX_NAME);
        // SAFETY: `name` is NUL-terminated and outlives the call. The mutex handle is
        // intentionally leaked: it must live as long as the process to hold the lock.
        unsafe {
            let handle = CreateMutexW(null(), 0, name.as_ptr());
            if handle == 0 {
                // Could not create the lock: fail open rather than refuse to start.
                return true;
            }
            GetLastError() != ERROR_ALREADY_EXISTS
        }
    }

    pub fn start(actions: TrayActions, initially_visible: bool) -> Option<Inner> {
        let (tx, rx) = mpsc::channel::<Hwnd>();
        let live_hwnd = Arc::new(Mutex::new(None));
        let thread_hwnd = Arc::clone(&live_hwnd);
        let thread = std::thread::Builder::new()
            .name("suzakud-tray".into())
            .spawn(move || run_tray(actions, initially_visible, thread_hwnd, tx))
            .ok()?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(hwnd) if hwnd != 0 => Some(Inner { live_hwnd, thread }),
            _ => {
                tracing::warn!("system tray window could not be created");
                None
            }
        }
    }

    pub fn stop(inner: Inner) {
        {
            let guard = inner.live_hwnd.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hwnd) = *guard {
                // SAFETY: holding `live_hwnd` guarantees `WM_DESTROY` cannot complete while
                // posting `WM_CLOSE`.
                unsafe {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
            }
        }
        let _ = inner.thread.join();
    }

    fn run_tray(
        actions: TrayActions,
        initially_visible: bool,
        live_hwnd: Arc<Mutex<Option<Hwnd>>>,
        ready: mpsc::Sender<Hwnd>,
    ) {
        let class_name = wide(CLASS_NAME);
        let title = wide(TOOLTIP);
        // SAFETY: standard Win32 window setup on this thread; all pointers are to locals that
        // outlive the calls using them, and the window procedure only touches thread-local state.
        unsafe {
            let instance = GetModuleHandleW(null());
            let icon = load_icon(instance);
            let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            STATE.with(|state| {
                *state.borrow_mut() = Some(TrayState {
                    server: actions.server,
                    on_quit: actions.on_quit,
                    icon,
                    taskbar_created,
                    live_hwnd: Arc::clone(&live_hwnd),
                    visible: initially_visible,
                    icon_added: false,
                });
            });

            let class = WndClassW {
                style: 0,
                wnd_proc: Some(wnd_proc),
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon,
                cursor: 0,
                background: 0,
                menu_name: null(),
                class_name: class_name.as_ptr(),
            };
            RegisterClassW(&class);

            // A hidden top-level window (not message-only) so it receives the `TaskbarCreated`
            // broadcast and can restore the icon after explorer.exe restarts.
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                instance,
                null(),
            );
            if hwnd == 0 {
                let _ = ready.send(0);
                STATE.with(|state| *state.borrow_mut() = None);
                return;
            }
            *live_hwnd.lock().unwrap_or_else(|e| e.into_inner()) = Some(hwnd);
            sync_icon(hwnd);
            let _ = ready.send(hwnd);

            let mut msg = Msg {
                hwnd: 0,
                message: 0,
                wparam: 0,
                lparam: 0,
                time: 0,
                pt: Point { x: 0, y: 0 },
            };
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        STATE.with(|state| *state.borrow_mut() = None);
    }

    /// Loads the embedded `phoenixd.exe` icon, falling back to the stock application icon.
    ///
    /// # Safety
    /// `instance` must be this module's handle.
    unsafe fn load_icon(instance: isize) -> isize {
        // SAFETY: documented Win32 calls; resource ids are passed as MAKEINTRESOURCE integers.
        unsafe {
            let cx = GetSystemMetrics(SM_CXSMICON);
            let cy = GetSystemMetrics(SM_CYSMICON);
            let icon = LoadImageW(
                instance,
                ICON_RESOURCE_ID as *const u16,
                IMAGE_ICON,
                cx,
                cy,
                0,
            );
            if icon != 0 {
                icon
            } else {
                LoadIconW(0, IDI_APPLICATION as *const u16)
            }
        }
    }

    fn notify_data(hwnd: Hwnd, icon: isize) -> NotifyIconData {
        // SAFETY: `NotifyIconData` is plain data for which all-zero bytes are a valid value.
        let mut data: NotifyIconData = unsafe { std::mem::zeroed() };
        data.cb_size = std::mem::size_of::<NotifyIconData>() as u32;
        data.hwnd = hwnd;
        data.id = TRAY_ICON_ID;
        data.flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.callback_message = WM_TRAYICON;
        data.icon = icon;
        for (slot, unit) in data.tip.iter_mut().zip(wide(TOOLTIP)) {
            *slot = unit;
        }
        data
    }

    fn add_icon(hwnd: Hwnd) -> bool {
        let icon = STATE.with(|state| state.borrow().as_ref().map_or(0, |s| s.icon));
        let data = notify_data(hwnd, icon);
        // SAFETY: `data` is a fully initialised NOTIFYICONDATAW with the correct `cb_size`.
        unsafe { Shell_NotifyIconW(NIM_ADD, &data) != 0 }
    }

    fn remove_icon(hwnd: Hwnd) {
        let data = notify_data(hwnd, 0);
        // SAFETY: as in `add_icon`.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data);
        }
    }

    /// Reconciles the OS notification icon with `TrayState::visible`, arming a Win32 retry timer
    /// if `Shell_NotifyIconW(NIM_ADD, ...)` fails transiently while Explorer is still starting.
    fn sync_icon(hwnd: Hwnd) {
        let (want_visible, already_added) = STATE.with(|state| {
            state
                .borrow()
                .as_ref()
                .map_or((false, false), |s| (s.visible, s.icon_added))
        });
        if want_visible {
            if !already_added {
                if add_icon(hwnd) {
                    STATE.with(|state| {
                        if let Some(s) = state.borrow_mut().as_mut() {
                            s.icon_added = true;
                        }
                    });
                    // SAFETY: clearing our own window timer on the tray thread.
                    unsafe {
                        KillTimer(hwnd, TIMER_RETRY_ADD);
                    }
                } else {
                    // Explorer may not be ready yet (boot storm); retry periodically until NIM_ADD succeeds.
                    // SAFETY: arming a timer on our own window on the tray thread.
                    unsafe {
                        SetTimer(hwnd, TIMER_RETRY_ADD, RETRY_ADD_MS, null());
                    }
                }
            }
        } else {
            // SAFETY: clearing any pending retry timer on the tray thread.
            unsafe {
                KillTimer(hwnd, TIMER_RETRY_ADD);
            }
            if already_added {
                remove_icon(hwnd);
                STATE.with(|state| {
                    if let Some(s) = state.borrow_mut().as_mut() {
                        s.icon_added = false;
                    }
                });
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        let taskbar_created =
            STATE.with(|state| state.borrow().as_ref().map_or(0, |s| s.taskbar_created));
        match msg {
            WM_TRAYICON => {
                match (lparam as u32) & 0xFFFF {
                    WM_LBUTTONDBLCLK => launch_desktop(),
                    WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                    _ => {}
                }
                0
            }
            WM_SET_TRAY_VISIBLE => {
                let visible = wparam != 0;
                STATE.with(|state| {
                    if let Some(s) = state.borrow_mut().as_mut() {
                        s.visible = visible;
                    }
                });
                sync_icon(hwnd);
                0
            }
            WM_TIMER if wparam == TIMER_RETRY_ADD => {
                sync_icon(hwnd);
                0
            }
            WM_CLOSE => {
                // SAFETY: destroying our own window on its owning thread.
                unsafe {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                // SAFETY: killing our own window timer on its owning thread.
                unsafe {
                    KillTimer(hwnd, TIMER_RETRY_ADD);
                }
                let was_added = STATE.with(|state| {
                    if let Some(s) = state.borrow_mut().as_mut() {
                        *s.live_hwnd.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        let added = s.icon_added;
                        s.icon_added = false;
                        added
                    } else {
                        false
                    }
                });
                if was_added {
                    remove_icon(hwnd);
                }
                // SAFETY: ends this thread's message loop.
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            _ if taskbar_created != 0 && msg == taskbar_created => {
                STATE.with(|state| {
                    if let Some(s) = state.borrow_mut().as_mut() {
                        s.icon_added = false;
                    }
                });
                sync_icon(hwnd);
                0
            }
            // SAFETY: forwarding an unhandled message with the original arguments.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn show_menu(hwnd: Hwnd) {
        let Some(server) = STATE.with(|state| state.borrow().as_ref().map(|s| s.server.clone()))
        else {
            return;
        };
        let lan = server.lan_enabled();
        let status = wide(&if lan {
            format!("Suzaku Server (mobile access on, port {})", server.port())
        } else {
            format!("Suzaku Server (127.0.0.1:{})", server.port())
        });
        let open = wide("Open Suzaku");
        let lan_toggle = wide(if lan {
            "Disable Mobile LAN Access"
        } else {
            "Enable Mobile LAN Access"
        });
        let copy_link = wide("Copy Mobile Pairing Link");
        let autostart = wide("Start with Windows");
        let quit = wide("Quit Suzaku Server");
        let autostart_flags = if autostart_enabled() {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        // The link only works while the phone can reach the daemon.
        let copy_flags = if lan {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };

        // SAFETY: the menu is created, shown and destroyed here; every text buffer outlives the
        // `AppendMenuW` call using it.
        let command = unsafe {
            let menu = CreatePopupMenu();
            if menu == 0 {
                return;
            }
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, status.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, CMD_OPEN, open.as_ptr());
            AppendMenuW(menu, MF_STRING, CMD_LAN, lan_toggle.as_ptr());
            AppendMenuW(menu, copy_flags, CMD_COPY_PAIRING, copy_link.as_ptr());
            AppendMenuW(menu, autostart_flags, CMD_AUTOSTART, autostart.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, CMD_QUIT, quit.as_ptr());

            let mut point = Point { x: 0, y: 0 };
            GetCursorPos(&mut point);
            // Required so the menu closes when the user clicks elsewhere.
            SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                point.x,
                point.y,
                0,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            command
        };

        match usize::try_from(command).unwrap_or(0) {
            CMD_OPEN => launch_desktop(),
            CMD_LAN => server.set_lan_enabled(!lan),
            CMD_COPY_PAIRING => match server.pairing_uri() {
                Some(uri) => {
                    if !copy_to_clipboard(hwnd, &uri) {
                        tracing::warn!("could not copy the pairing link to the clipboard");
                    }
                }
                None => tracing::warn!("no LAN or Tailscale address found for the pairing link"),
            },
            CMD_AUTOSTART => {
                if !set_autostart(!autostart_enabled()) {
                    tracing::warn!("could not update the Start with Windows registry entry");
                }
            }
            CMD_QUIT => {
                STATE.with(|state| {
                    if let Some(state) = state.borrow().as_ref() {
                        (state.on_quit)();
                    }
                });
                // SAFETY: destroying our own window on its owning thread.
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
            _ => {}
        }
    }

    /// Puts `text` on the clipboard as `CF_UNICODETEXT`. The clipboard owns the memory once
    /// `SetClipboardData` succeeds; on any earlier failure the block is freed here.
    fn copy_to_clipboard(hwnd: Hwnd, text: &str) -> bool {
        let data = wide(text);
        let bytes = data.len() * 2;
        // SAFETY: standard clipboard sequence; `data` outlives the copy, the global block is
        // locked only while written, and ownership passes to the system on success.
        unsafe {
            if OpenClipboard(hwnd) == 0 {
                return false;
            }
            let mut ok = false;
            EmptyClipboard();
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if handle != 0 {
                let target = GlobalLock(handle);
                if target.is_null() {
                    GlobalFree(handle);
                } else {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr().cast::<u8>(),
                        target.cast::<u8>(),
                        bytes,
                    );
                    GlobalUnlock(handle);
                    if SetClipboardData(CF_UNICODETEXT, handle) != 0 {
                        ok = true;
                    } else {
                        GlobalFree(handle);
                    }
                }
            }
            CloseClipboard();
            ok
        }
    }

    /// Starts the sibling `suzaku.exe` (or the legacy `phoenix-desktop.exe`) detached and
    /// without a console window.
    fn launch_desktop() {
        let desktop = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
            .and_then(|dir| super::find_desktop_exe(&dir, &super::DESKTOP_EXE_NAMES));
        match desktop {
            Some(path) => {
                if let Err(error) = Command::new(&path).creation_flags(CREATE_NO_WINDOW).spawn() {
                    tracing::warn!(%error, path = %path.display(), "could not launch Suzaku");
                }
            }
            None => tracing::warn!("suzaku.exe not found next to suzakud.exe"),
        }
    }

    fn autostart_enabled() -> bool {
        run_value_present(RUN_VALUE) || run_value_present(LEGACY_RUN_VALUE)
    }

    fn run_value_present(name: &str) -> bool {
        let key_name = wide(RUN_KEY);
        let value_name = wide(name);
        let mut key: isize = 0;
        // SAFETY: out-pointers reference locals; the key is closed before returning.
        unsafe {
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key_name.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut key,
            ) != 0
            {
                return false;
            }
            let found = RegQueryValueExW(
                key,
                value_name.as_ptr(),
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            ) == 0;
            RegCloseKey(key);
            found
        }
    }

    fn set_autostart(enable: bool) -> bool {
        let exe: Option<PathBuf> = std::env::current_exe().ok();
        let key_name = wide(RUN_KEY);
        let value_name = wide(RUN_VALUE);
        let mut key: isize = 0;
        // SAFETY: out-pointers reference locals; the key is closed before returning and the
        // value buffer outlives `RegSetValueExW`.
        unsafe {
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key_name.as_ptr(),
                0,
                null(),
                0,
                KEY_SET_VALUE,
                null(),
                &mut key,
                null_mut(),
            ) != 0
            {
                return false;
            }
            // The legacy `PhoenixServer` entry goes either way: enabling rewrites it under the
            // Suzaku name, disabling must not leave it behind to start the server anyway.
            let legacy = wide(LEGACY_RUN_VALUE);
            let _ = RegDeleteValueW(key, legacy.as_ptr());
            let ok = if enable {
                match exe {
                    Some(exe) => {
                        let command = wide(&format!("\"{}\"", exe.display()));
                        let bytes = u32::try_from(command.len() * 2).unwrap_or(u32::MAX);
                        RegSetValueExW(
                            key,
                            value_name.as_ptr(),
                            0,
                            REG_SZ,
                            command.as_ptr().cast::<u8>(),
                            bytes,
                        ) == 0
                    }
                    None => false,
                }
            } else {
                // A missing value already means "disabled".
                let _ = RegDeleteValueW(key, value_name.as_ptr());
                true
            };
            RegCloseKey(key);
            ok
        }
    }
}

/// `HKCU\…\Run` value name of the "Start with Windows" entry.
#[cfg_attr(not(windows), allow(dead_code))]
const AUTOSTART_VALUE: &str = "SuzakuServer";
/// The pre-rebrand value name, read for compatibility and cleaned up on toggle.
#[cfg_attr(not(windows), allow(dead_code))]
const LEGACY_AUTOSTART_VALUE: &str = "PhoenixServer";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_entry_is_branded_suzaku_with_the_legacy_name_kept_for_cleanup() {
        assert_eq!(AUTOSTART_VALUE, "SuzakuServer");
        assert_eq!(LEGACY_AUTOSTART_VALUE, "PhoenixServer");
        assert_ne!(AUTOSTART_VALUE, LEGACY_AUTOSTART_VALUE);
    }

    #[test]
    fn a_second_background_server_finds_the_instance_lock_busy_until_the_first_exits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = match try_instance_lock(dir.path()) {
            InstanceLock::Held(file) => file,
            _ => panic!("the first server takes the lock"),
        };
        assert!(dir.path().join(INSTANCE_LOCK_FILE).is_file());
        assert!(
            matches!(try_instance_lock(dir.path()), InstanceLock::Busy),
            "a second server sees the lock taken and exits quietly"
        );
        drop(first);
        assert!(
            matches!(try_instance_lock(dir.path()), InstanceLock::Held(_)),
            "the lock frees when the first server exits"
        );
    }

    #[test]
    fn the_instance_lock_creates_a_missing_user_dir_and_fails_open_when_unusable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("fresh").join("suzaku");
        assert!(matches!(try_instance_lock(&nested), InstanceLock::Held(_)));

        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").expect("blocker file");
        assert!(matches!(
            try_instance_lock(&blocker.join("suzaku")),
            InstanceLock::Unavailable
        ));
    }

    #[test]
    fn desktop_launcher_prefers_suzaku_and_falls_back_to_the_legacy_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let names = ["suzaku", "phoenix-desktop"];
        assert_eq!(find_desktop_exe(dir.path(), &names), None);

        std::fs::write(dir.path().join("phoenix-desktop"), b"old").expect("legacy exe");
        assert_eq!(
            find_desktop_exe(dir.path(), &names),
            Some(dir.path().join("phoenix-desktop")),
            "an install that only ships the old binary still launches"
        );

        std::fs::write(dir.path().join("suzaku"), b"new").expect("suzaku exe");
        assert_eq!(
            find_desktop_exe(dir.path(), &names),
            Some(dir.path().join("suzaku")),
            "suzaku wins whenever it exists"
        );
    }

    #[test]
    fn desktop_exe_names_list_suzaku_first() {
        assert!(DESKTOP_EXE_NAMES[0].starts_with("suzaku"));
        assert!(DESKTOP_EXE_NAMES[1].starts_with("phoenix-desktop"));
    }
}
