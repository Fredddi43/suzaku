//! Child processes that die with the app, even when it crashes or is killed.
//!
//! A `llama-server` holds gigabytes of video memory, so it must not outlive Suzaku:
//!
//! * **Windows:** the child is assigned to a job object created with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The job's only handle belongs to this process, so when
//!   the process ends in any way the OS kills everything in the job.
//! * **Linux:** the child asks the kernel for `SIGKILL` when its parent dies
//!   (`prctl(PR_SET_PDEATHSIG)`). The kernel ties that to the parent *thread*, so every guarded
//!   child is spawned from one long-lived supervisor thread that never exits before the process.
//! * **macOS:** no parent-death signal exists, so each guarded child gets a small watchdog
//!   process. A double fork (adopted by launchd, so it is never left as our zombie) closes
//!   every inherited descriptor and `execve`s this same binary with a hidden argument, which
//!   [`run_watchdog_if_requested`] at the top of `main` turns into the watchdog: it waits in
//!   `kqueue` for either this process or the child to exit. If this process goes first, the
//!   watchdog `SIGKILL`s the child; either way it then exits. The exec matters: a bare fork
//!   would keep a copy of every page this process changes later, for as long as the child
//!   runs. `spawn_guarded` returns only after the watchdog has registered both exits, so none
//!   can slip through.
//!
//! Clean quits also stop servers directly ([`crate::llama_runtime::kill_all_servers`]). As a last
//! line of defence on Unix, the desktop reaps servers an earlier run left behind at startup
//! ([`reap_stale_servers`]), after checking that each process is still an orphaned
//! `llama-server` so a reused process id is never signalled.

use std::io;
use std::process::{Child, Command};

/// Spawns `command` so the child cannot outlive this process (where the OS allows it).
pub fn spawn_guarded(command: Command) -> io::Result<Child> {
    imp::spawn(command)
}

/// Call first thing in `main` of every binary that calls [`spawn_guarded`].
///
/// On macOS the watchdog of a guarded child is this same binary, started again with a hidden
/// argument: when this process is that watchdog, this runs it and never returns. Otherwise it
/// returns at once and lets [`spawn_guarded`] start watchdogs that way (a binary that does not
/// call it gets watchdogs that are plain forks, which keep a copy of its memory). A no-op on
/// other systems.
pub fn run_watchdog_if_requested() {
    #[cfg(target_os = "macos")]
    imp::run_if_requested();
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command};
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    /// The process-wide job. Its handle is never closed: the OS closing it at exit is the point.
    struct Job(HANDLE);
    // SAFETY: a job handle is just a kernel object reference, usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    fn job() -> io::Result<&'static Job> {
        static JOB: OnceLock<Result<Job, i32>> = OnceLock::new();
        let made = JOB.get_or_init(|| {
            // SAFETY: plain Win32 calls with valid arguments; the info struct is zeroed first.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error().raw_os_error().unwrap_or(-1));
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    let err = io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                    CloseHandle(handle);
                    return Err(err);
                }
                Ok(Job(handle))
            }
        });
        made.as_ref()
            .map_err(|code| io::Error::from_raw_os_error(*code))
    }

    pub fn spawn(mut command: Command) -> io::Result<Child> {
        let job = job()?;
        let mut child = command.spawn()?;
        // SAFETY: `child` owns a valid process handle for the duration of the call.
        let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
        if assigned == 0 {
            let error = io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                error.kind(),
                format!("could not tie the process to Suzaku's job object: {error}"),
            ));
        }
        Ok(child)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Mutex, OnceLock};

    type Job = (Command, Sender<io::Result<Child>>);

    /// The thread every guarded child is spawned from. `PR_SET_PDEATHSIG` fires when the spawning
    /// *thread* exits, so it must outlive every short-lived worker: it only ends with the process.
    fn supervisor() -> &'static Mutex<Sender<Job>> {
        static SUPERVISOR: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
        SUPERVISOR.get_or_init(|| {
            let (tx, rx) = channel::<Job>();
            std::thread::Builder::new()
                .name("suzaku-process-supervisor".into())
                .spawn(move || {
                    for (mut command, reply) in rx {
                        let parent = std::process::id() as libc::pid_t;
                        // SAFETY: the closure runs in the forked child before exec and only calls
                        // async-signal-safe functions (prctl, getppid, _exit).
                        unsafe {
                            command.pre_exec(move || {
                                if libc::prctl(
                                    libc::PR_SET_PDEATHSIG,
                                    libc::SIGKILL as libc::c_ulong,
                                    0,
                                    0,
                                    0,
                                ) != 0
                                {
                                    return Err(io::Error::last_os_error());
                                }
                                // The parent may already have died between fork and prctl.
                                if libc::getppid() != parent {
                                    libc::_exit(1);
                                }
                                Ok(())
                            });
                        }
                        let _ = reply.send(command.spawn());
                    }
                })
                .expect("failed to start the process supervisor thread");
            Mutex::new(tx)
        })
    }

    pub fn spawn(command: Command) -> io::Result<Child> {
        let (reply_tx, reply_rx) = channel();
        supervisor()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send((command, reply_tx))
            .map_err(|_| io::Error::other("the process supervisor thread has stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| io::Error::other("the process supervisor thread has stopped"))?
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CString, OsString};
    use std::io;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Argument that makes this binary run as a watchdog ([`super::run_watchdog_if_requested`]).
    pub const WATCHDOG_ARG: &str = "--suzaku-process-watchdog";
    /// Environment variable carrying `"<parent> <child> <ready fd>"` to the watchdog.
    pub const WATCHDOG_ENV: &str = "SUZAKU_PROCESS_WATCHDOG";

    /// Set by [`super::run_watchdog_if_requested`]: this binary's `main` starts the watchdog, so
    /// it can be exec'd. Without it the watchdog stays a plain fork of this process.
    static EXEC_ENTRY: AtomicBool = AtomicBool::new(false);

    pub fn enable_exec_entry() {
        EXEC_ENTRY.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    thread_local! {
        /// The pid of the last watchdog this thread armed, for tests. Per thread, so tests that
        /// spawn guarded processes in parallel can't overwrite each other's.
        pub static LAST_WATCHDOG: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    }

    pub fn spawn(mut command: Command) -> io::Result<Child> {
        let mut child = command.spawn()?;
        let pid = libc::pid_t::try_from(child.id())
            .map_err(|_| io::Error::other("process id out of range"));
        if let Err(error) = pid.and_then(watch) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                error.kind(),
                format!("could not start the watchdog that stops the process with Suzaku: {error}"),
            ));
        }
        Ok(child)
    }

    fn errno() -> libc::c_int {
        // SAFETY: `__error` returns this thread's errno slot.
        unsafe { *libc::__error() }
    }

    /// Everything `execve` needs, built before forking (the forked branch must not allocate).
    struct ExecPlan {
        path: CString,
        _argv: Vec<CString>,
        argv: Vec<*const libc::c_char>,
        _envp: Vec<CString>,
        envp: Vec<*const libc::c_char>,
        dev_null: CString,
    }

    fn cstring(bytes: Vec<u8>) -> io::Result<CString> {
        CString::new(bytes).map_err(|_| io::Error::other("NUL byte in a watchdog argument"))
    }

    /// The command line that re-enters this binary as a watchdog, or `None` when its `main`
    /// does not handle that ([`EXEC_ENTRY`]).
    fn exec_plan(
        parent: libc::pid_t,
        child: libc::pid_t,
        ready: libc::c_int,
    ) -> io::Result<Option<ExecPlan>> {
        let args: Vec<&str> = if cfg!(test) {
            // The unit-test binary has no `main` of ours: run the test that hosts the watchdog.
            vec![
                "--exact",
                "process_guard::tests::watchdog_entry",
                "--test-threads=1",
            ]
        } else if EXEC_ENTRY.load(Ordering::SeqCst) {
            vec![WATCHDOG_ARG]
        } else {
            return Ok(None);
        };
        let exe = std::env::current_exe()?;
        let path = cstring(exe.as_os_str().as_bytes().to_vec())?;
        let mut argv_owned = vec![path.clone()];
        for arg in args {
            argv_owned.push(cstring(arg.as_bytes().to_vec())?);
        }
        let mut envp_owned = Vec::new();
        for (key, value) in std::env::vars_os() {
            if key == WATCHDOG_ENV {
                continue;
            }
            let mut pair: OsString = key;
            pair.push("=");
            pair.push(value);
            envp_owned.push(cstring(pair.into_vec())?);
        }
        envp_owned.push(cstring(
            format!("{WATCHDOG_ENV}={parent} {child} {ready}").into_bytes(),
        )?);
        let argv = argv_owned
            .iter()
            .map(|a| a.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        let envp = envp_owned
            .iter()
            .map(|e| e.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        Ok(Some(ExecPlan {
            path,
            _argv: argv_owned,
            argv,
            _envp: envp_owned,
            envp,
            dev_null: cstring(b"/dev/null".to_vec())?,
        }))
    }

    /// Determines a tight upper bound on open file descriptors to close in `forked()`,
    /// reading `/dev/fd` before `fork()` so huge `RLIMIT_NOFILE` values never stall the child
    /// on millions of `close()` syscalls.
    fn close_fd_limit(ready: libc::c_int) -> libc::c_int {
        const FALLBACK_MAX_FD: libc::c_int = 65_536;
        const MARGIN: libc::c_int = 256;
        let mut max_open = ready.max(2);
        if let Ok(entries) = std::fs::read_dir("/dev/fd") {
            for entry in entries.flatten() {
                if let Some(fd) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<libc::c_int>().ok())
                {
                    max_open = max_open.max(fd);
                }
            }
            return max_open.saturating_add(MARGIN);
        }
        // SAFETY: `getdtablesize` takes no pointers and cannot fail.
        let table = unsafe { libc::getdtablesize() };
        table
            .clamp(256, FALLBACK_MAX_FD)
            .max(ready.saturating_add(1))
    }

    /// Starts the watchdog for `child` and waits until it is armed (see the module docs).
    fn watch(child: libc::pid_t) -> io::Result<()> {
        // SAFETY: plain libc calls on descriptors and process ids owned here. The forked branch
        // only calls async-signal-safe functions (`forked` documents this) and never returns.
        unsafe {
            let parent = libc::getpid();
            let mut fds = [0 as libc::c_int; 2];
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let (ready_read, mut ready_write) = (fds[0], fds[1]);
            // Keep the pipe out of processes other threads spawn meanwhile.
            libc::fcntl(ready_read, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(ready_write, libc::F_SETFD, libc::FD_CLOEXEC);
            // If stdin/stdout/stderr were closed and `pipe()` assigned `ready_write` to fd 0..=2,
            // relocate it to >= 3 so redirecting stdio to `/dev/null` in `forked()` cannot collide.
            if ready_write < 3 {
                let moved = libc::fcntl(ready_write, libc::F_DUPFD_CLOEXEC, 3);
                if moved >= 0 {
                    libc::close(ready_write);
                    ready_write = moved;
                }
            }
            let plan = match exec_plan(parent, child, ready_write) {
                Ok(plan) => plan,
                Err(error) => {
                    libc::close(ready_read);
                    libc::close(ready_write);
                    return Err(error);
                }
            };
            let close_limit = close_fd_limit(ready_write);
            let first = libc::fork();
            if first < 0 {
                let error = io::Error::last_os_error();
                libc::close(ready_read);
                libc::close(ready_write);
                return Err(error);
            }
            if first == 0 {
                forked(parent, child, ready_write, close_limit, plan.as_ref());
            }
            libc::close(ready_write);
            // The intermediate child exits as soon as it has forked the watchdog.
            let mut status = 0;
            while libc::waitpid(first, &mut status, 0) < 0 && errno() == libc::EINTR {}
            let mut armed = [0u8; 4];
            let mut got = 0usize;
            while got < armed.len() {
                let n = libc::read(
                    ready_read,
                    armed[got..].as_mut_ptr().cast(),
                    armed.len() - got,
                );
                if n < 0 && errno() == libc::EINTR {
                    continue;
                }
                if n <= 0 {
                    break;
                }
                got += n as usize;
            }
            libc::close(ready_read);
            drop(plan);
            if got == armed.len() {
                #[cfg(test)]
                LAST_WATCHDOG.set(i32::from_le_bytes(armed));
                Ok(())
            } else {
                Err(io::Error::other("the watchdog exited before it was armed"))
            }
        }
    }

    /// The forked branch: never returns.
    ///
    /// # Safety
    ///
    /// Runs in a child forked from a multi-threaded process, so it may only call
    /// async-signal-safe functions: `setsid`, `fork`, `_exit`, `getdtablesize`, `close`,
    /// `open`, `dup2`, `fcntl`, `execve` and (in [`watch_loop`]) `getpid`, `kqueue`, `kevent`,
    /// `write`, `kill`. No allocation, no locks, no Rust std I/O.
    unsafe fn forked(
        parent: libc::pid_t,
        child: libc::pid_t,
        ready: libc::c_int,
        close_limit: libc::c_int,
        plan: Option<&ExecPlan>,
    ) -> ! {
        unsafe {
            // A session of its own: a Ctrl-C or SIGHUP to Suzaku's process group must not stop
            // the watchdog before it has stopped the child.
            libc::setsid();
            let pid = libc::fork();
            if pid != 0 {
                libc::_exit(if pid < 0 { 1 } else { 0 });
            }
            // Adopted by launchd now. Drop inherited descriptors (sockets, file locks,
            // pipes of other children) except the readiness pipe.
            for fd in 0..close_limit {
                if fd != ready {
                    libc::close(fd);
                }
            }
            if let Some(plan) = plan {
                // Replace this copy of Suzaku's memory with a fresh start of the binary: a
                // fork would keep every page Suzaku later changes alive here, for as long as
                // the child runs. Standard streams point at /dev/null.
                let null = libc::open(plan.dev_null.as_ptr(), libc::O_RDWR);
                if null >= 0 {
                    for fd in 0..3 {
                        if fd != ready && fd != null {
                            libc::dup2(null, fd);
                        }
                    }
                    if null > 2 && null != ready {
                        libc::close(null);
                    }
                }
                libc::fcntl(ready, libc::F_SETFD, 0);
                libc::execve(plan.path.as_ptr(), plan.argv.as_ptr(), plan.envp.as_ptr());
                // Exec failed: still guard the child, from this fork.
            }
            watch_loop(parent, child, ready)
        }
    }

    fn proc_exit_event(pid: libc::pid_t) -> libc::kevent {
        libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        }
    }

    /// Waits for `parent` or `child` to exit and kills `child` if `parent` goes first. Reports
    /// on `ready` (its own pid) once both are watched. Never returns.
    ///
    /// # Safety
    ///
    /// Async-signal-safe (it also runs in a plain fork): see [`forked`].
    pub unsafe fn watch_loop(parent: libc::pid_t, child: libc::pid_t, ready: libc::c_int) -> ! {
        unsafe {
            let queue = libc::kqueue();
            if queue < 0 {
                libc::_exit(1);
            }
            let watch_parent = proc_exit_event(parent);
            if libc::kevent(
                queue,
                &watch_parent,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            ) < 0
            {
                // Suzaku is already gone: stop the child now.
                libc::kill(child, libc::SIGKILL);
                libc::_exit(0);
            }
            let watch_child = proc_exit_event(child);
            let child_alive = libc::kevent(
                queue,
                &watch_child,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            ) >= 0;
            let me = libc::getpid().to_le_bytes();
            libc::write(ready, me.as_ptr().cast(), me.len());
            libc::close(ready);
            if !child_alive {
                libc::_exit(0);
            }
            loop {
                let mut events: [libc::kevent; 2] = std::mem::zeroed();
                let n = libc::kevent(
                    queue,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    2,
                    std::ptr::null(),
                );
                if n < 0 {
                    if *libc::__error() == libc::EINTR {
                        continue;
                    }
                    libc::_exit(1);
                }
                let events = &events[..n as usize];
                // The child exiting first (even in the same batch) means its pid may already be
                // reaped and reused: never signal it then.
                if events.iter().any(|e| e.ident == child as libc::uintptr_t) {
                    libc::_exit(0);
                }
                if events.iter().any(|e| e.ident == parent as libc::uintptr_t) {
                    libc::kill(child, libc::SIGKILL);
                    libc::_exit(0);
                }
            }
        }
    }

    /// The watchdog request in this process's environment, if it was started as one.
    pub fn requested() -> Option<(libc::pid_t, libc::pid_t, libc::c_int)> {
        let value = std::env::var(WATCHDOG_ENV).ok()?;
        let mut parts = value.split(' ').map(str::parse::<i32>);
        let (Some(Ok(parent)), Some(Ok(child)), Some(Ok(ready)), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        // Never accept pid 0, 1 or a negative pid: `kill` would signal a process group, launchd
        // or every process this user owns.
        (parent > 1 && child > 1 && ready >= 0).then_some((parent, child, ready))
    }

    pub fn run_if_requested() {
        if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(WATCHDOG_ARG)) {
            let Some((parent, child, ready)) = requested() else {
                // Started as a watchdog without a valid request: exit rather than start the app.
                std::process::exit(2);
            };
            // SAFETY: called first thing in `main`; the descriptor was handed over by the
            // spawning process.
            unsafe { watch_loop(parent, child, ready) }
        }
        enable_exec_entry();
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
mod imp {
    use std::io;
    use std::process::{Child, Command};

    /// No parent-death guard on this OS: see the module docs for the best-effort cleanup.
    pub fn spawn(mut command: Command) -> io::Result<Child> {
        command.spawn()
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use std::io;
    use std::process::{Child, Command};

    pub fn spawn(mut command: Command) -> io::Result<Child> {
        command.spawn()
    }
}

// ── Reaping a server a crash left behind ─────────────────────────────────────────────────

fn pid_file_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &LOCK
}

fn write_pid_file_atomic(pid_file: &std::path::Path, contents: &str) {
    let _ = phoenix_core::atomic_fs::write(
        pid_file,
        contents.as_bytes(),
        phoenix_core::atomic_fs::WriteOptions::FILE_SYNCED.create_parent(),
    );
}

/// Remembers a started server in `pid_file` (one pid per line).
pub fn record_pid(pid_file: &std::path::Path, pid: u32) {
    let _guard = pid_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut lines: Vec<String> = std::fs::read_to_string(pid_file)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(ToString::to_string)
        .collect();
    let pid_str = pid.to_string();
    if !lines.iter().any(|l| l.trim() == pid_str) {
        lines.push(pid_str);
    }
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    write_pid_file_atomic(pid_file, &body);
}

/// Forgets a stopped server.
pub fn forget_pid(pid_file: &std::path::Path, pid: u32) {
    let _guard = pid_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let Ok(text) = std::fs::read_to_string(pid_file) else {
        return;
    };
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty() && l.trim().parse::<u32>().ok() != Some(pid))
        .collect();
    let body: String = kept.iter().map(|l| format!("{l}\n")).collect();
    write_pid_file_atomic(pid_file, &body);
}

/// Stops servers an earlier run left behind (it crashed or was killed) and empties `pid_file`.
/// Unix only: Windows' job object makes this unnecessary. A pid is signalled only while it is
/// still a `llama-server` whose parent is init/launchd, so a reused pid is never touched.
pub fn reap_stale_servers(pid_file: &std::path::Path) -> usize {
    let _guard = pid_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let Ok(text) = std::fs::read_to_string(pid_file) else {
        return 0;
    };
    #[cfg(unix)]
    let reaped = reap_listed(&text);
    #[cfg(not(unix))]
    let reaped = {
        let _ = &text;
        0
    };
    write_pid_file_atomic(pid_file, "");
    reaped
}

#[cfg(unix)]
fn reap_listed(text: &str) -> usize {
    let mut reaped = 0;
    for pid in text.lines().filter_map(|l| l.trim().parse::<u32>().ok()) {
        let Ok(out) = Command::new("ps")
            .args(["-o", "ppid=,command=", "-p", &pid.to_string()])
            .output()
        else {
            continue;
        };
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let mut parts = line.splitn(2, char::is_whitespace);
        let ppid = parts.next().and_then(|p| p.trim().parse::<u32>().ok());
        let command = parts.next().unwrap_or("");
        if ppid == Some(1)
            && command.contains("llama-server")
            && Command::new("kill")
                .arg(pid.to_string())
                .output()
                .is_ok_and(|o| o.status.success())
        {
            reaped += 1;
        }
    }
    reaped
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(unix, windows))]
    use std::process::Stdio;

    #[cfg(unix)]
    #[test]
    fn a_guarded_child_runs_and_can_be_waited_for_from_any_thread() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 7"]).stdin(Stdio::null());
        let mut child = spawn_guarded(command).unwrap();
        // Spawned on the supervisor thread, waited here on another: both must work.
        let status = std::thread::spawn(move || child.wait().unwrap())
            .join()
            .unwrap();
        assert_eq!(status.code(), Some(7));
    }

    // The file lock identifies this exact process without /proc or a PID lookup.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_child_dies_when_its_spawning_process_is_killed() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("guarded.lock");
        let probe = std::fs::File::create(&marker).unwrap();
        let alive = || match probe.try_lock() {
            Ok(()) => {
                probe.unlock().unwrap();
                false
            }
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(e) => panic!("lock probe failed: {e}"),
        };
        let mut parent = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "process_guard::tests::guarded_worker"])
            .env("SUZAKU_GUARD_TEST_MARKER", &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !alive() {
            assert!(
                parent.try_wait().unwrap().is_none(),
                "the parent exited before starting the worker"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        parent.kill().unwrap();
        parent.wait().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while alive() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        assert!(!alive(), "the worker outlived its killed parent");
    }

    /// A short-lived thread launches a guarded copy of this test. Its lock
    /// will be released when the OS stops it along with its parent.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn guarded_worker() {
        let Some(marker) = std::env::var_os("SUZAKU_GUARD_TEST_MARKER") else {
            return;
        };
        if std::env::var_os("SUZAKU_GUARD_TEST_CHILD").is_some() {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(marker)
                .unwrap();
            file.lock().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(35));
            return;
        }
        let mut child = std::thread::spawn(|| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "process_guard::tests::guarded_worker"])
                .env("SUZAKU_GUARD_TEST_CHILD", "1");
            spawn_guarded(command).unwrap()
        })
        .join()
        .unwrap();
        child.wait().unwrap();
    }

    /// Hosts the macOS watchdog in the unit-test binary, which has no `main` of ours: the
    /// watchdog is exec'd as `<test binary> --exact process_guard::tests::watchdog_entry`.
    #[cfg(target_os = "macos")]
    #[test]
    fn watchdog_entry() {
        if let Some((parent, child, ready)) = imp::requested() {
            // SAFETY: the descriptor was handed over by the spawning test process.
            unsafe { imp::watch_loop(parent, child, ready) }
        }
    }

    /// The watchdog is a fresh exec of the binary (not a fork that would keep this process's
    /// memory), and it goes away once the child it guards has exited.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_watchdog_is_an_exec_and_exits_with_its_child() {
        let mut command = Command::new("sleep");
        command.arg("0.5").stdin(Stdio::null());
        let mut child = spawn_guarded(command).unwrap();
        let watchdog = imp::LAST_WATCHDOG.get();
        assert!(watchdog > 0, "the watchdog reported its pid");
        let ps = Command::new("ps")
            .args(["-o", "ppid=,command=", "-p", &watchdog.to_string()])
            .output()
            .unwrap();
        let line = String::from_utf8_lossy(&ps.stdout).to_string();
        assert!(
            line.contains("process_guard::tests::watchdog_entry"),
            "the watchdog runs the exec'd entry point, not a fork: {line:?}"
        );
        assert_eq!(
            line.split_whitespace().next(),
            Some("1"),
            "launchd adopted the watchdog: {line:?}"
        );
        child.wait().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            // SAFETY: signal 0 only checks that the pid exists.
            let alive = unsafe { libc::kill(watchdog, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the watchdog outlived the child it guarded"
            );
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }

    #[test]
    fn pid_files_record_and_forget() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("p/servers.pid");
        record_pid(&f, 10);
        record_pid(&f, 20);
        forget_pid(&f, 10);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "20\n");
    }

    #[cfg(unix)]
    #[test]
    fn reaping_never_signals_a_process_that_is_not_an_orphaned_llama_server() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("servers.pid");
        // A live, unrelated process (our own test process, whose parent is not init) and a pid
        // that does not exist.
        let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
        record_pid(&f, sleeper.id());
        record_pid(&f, std::process::id());
        record_pid(&f, 4_000_000);
        assert_eq!(reap_stale_servers(&f), 0);
        assert!(
            sleeper.try_wait().unwrap().is_none(),
            "an unrelated process must not be killed"
        );
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "",
            "the pid file is emptied"
        );
        sleeper.kill().unwrap();
        let _ = sleeper.wait();
    }
}
