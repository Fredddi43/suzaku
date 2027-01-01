//! A child process that is stopped together with everything it started.
//!
//! The autotagger is `run.cmd` → `cmd.exe` → `python.exe` → `score_local.py` (a second python), so killing the process
//! that was spawned would leave the GPU job running. [`TreeChild`] puts the child in a group the whole tree belongs to:
//!
//! - **Windows**: a Job Object with `KILL_ON_JOB_CLOSE`. Dropping the handle, ending the app (even by a crash) or
//!   [`TreeChild::kill_tree`] terminates every process in the job. The child gets no console window.
//! - **Unix**: its own process group; [`TreeChild::terminate_tree`] sends `SIGTERM` to the group and
//!   [`TreeChild::kill_tree`] `SIGKILL`.
//!
//! Dropping a `TreeChild` kills the tree and reaps the child, so a job that is forgotten cannot outlive the app.

use std::io;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

#[cfg(windows)]
mod win;

/// A running child and the group of processes it started.
pub struct TreeChild {
    child: Child,
    #[cfg(windows)]
    job: win::Job,
}

impl TreeChild {
    /// Spawns `cmd` with piped stdout and stderr and no stdin, as the leader of a new kill-together group.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        Self::spawn_with_stdio(cmd, Stdio::null())
    }

    /// Spawns `cmd` with piped stdin, stdout, and stderr, as the leader of a new kill-together group.
    pub fn spawn_piped_stdin(cmd: &mut Command) -> io::Result<Self> {
        Self::spawn_with_stdio(cmd, Stdio::piped())
    }

    fn spawn_with_stdio(cmd: &mut Command, stdin: Stdio) -> io::Result<Self> {
        cmd.stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn()?;
        #[cfg(windows)]
        {
            let job = match win::Job::new().and_then(|job| job.assign(&child).map(|()| job)) {
                Ok(job) => job,
                Err(e) => {
                    let mut child = child;
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
            };
            Ok(Self { child, job })
        }
        #[cfg(not(windows))]
        Ok(Self { child })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    /// Asks the tree to stop. Unix: `SIGTERM` to the group (a script may clean up and exit). Windows has no such
    /// signal for console programs, so this is the same as [`TreeChild::kill_tree`].
    pub fn terminate_tree(&mut self) {
        #[cfg(unix)]
        self.signal_group(libc::SIGTERM);
        #[cfg(windows)]
        self.job.terminate();
    }

    /// Kills every process of the tree.
    pub fn kill_tree(&mut self) {
        #[cfg(unix)]
        self.signal_group(libc::SIGKILL);
        #[cfg(windows)]
        self.job.terminate();
    }

    #[cfg(unix)]
    fn signal_group(&self, sig: i32) {
        // `process_group(0)` made the child's pid the group id. Only signal while the child is still ours (not yet reaped).
        let pgid = self.child.id() as i32;
        // SAFETY: killpg takes plain integers; a stale group id at worst signals nothing.
        unsafe {
            libc::killpg(pgid, sig);
        }
    }
}

/// Spawns `cmd` detached from this process's terminal/session/job with null stdio so a background
/// daemon outlives the desktop app even when the desktop was launched from a terminal, IDE, or
/// Windows Job Object with `KILL_ON_JOB_CLOSE`.
pub fn spawn_detached(cmd: &mut Command) -> io::Result<Child> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Start a new session (and process group with no controlling terminal) so closing a
        // parent terminal or session leaves the daemon alive.
        // SAFETY: `setsid` is async-signal-safe and touches no memory of the parent.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const ERROR_ACCESS_DENIED: i32 = 5;
        win::clear_std_handle_inheritance();
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(child) => Ok(child),
            Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                // Some parent job objects disallow breakaway; fall back cleanly to CREATE_NO_WINDOW.
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd.spawn()
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        cmd.spawn()
    }
}

impl Drop for TreeChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.kill_tree();
        } else {
            // The leader is gone but a descendant may linger (the group id is only reused after the last member exits).
            #[cfg(unix)]
            self.signal_group(libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks existence.
        unsafe { libc::kill(pid, 0) == 0 && !is_zombie(pid) }
    }

    #[cfg(target_os = "linux")]
    fn is_zombie(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| {
                s.rsplit(')')
                    .next()
                    .is_some_and(|rest| rest.trim_start().starts_with('Z'))
            })
            .unwrap_or(true)
    }

    /// No /proc outside Linux: ask `ps` for the state (empty once the process is gone).
    #[cfg(not(target_os = "linux"))]
    fn is_zombie(pid: i32) -> bool {
        Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .trim_start()
                    .starts_with('Z')
            })
    }

    fn wait_dead(pid: i32) -> bool {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if !alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// `sh` starts a grandchild (`sleep`) and prints its pid, then waits.
    fn spawn_with_grandchild() -> (TreeChild, i32) {
        let mut c =
            TreeChild::spawn(Command::new("sh").args(["-c", "sleep 300 & echo $!; wait"])).unwrap();
        let mut line = String::new();
        BufReader::new(c.take_stdout().unwrap())
            .read_line(&mut line)
            .unwrap();
        (c, line.trim().parse().unwrap())
    }

    #[test]
    fn kill_tree_takes_the_grandchild_too() {
        let (mut c, grandchild) = spawn_with_grandchild();
        assert!(alive(grandchild));
        c.kill_tree();
        c.wait().unwrap();
        assert!(wait_dead(grandchild), "the grandchild survived kill_tree");
    }

    #[test]
    fn terminate_tree_is_sigterm_to_the_group() {
        let (mut c, grandchild) = spawn_with_grandchild();
        c.terminate_tree();
        let status = c.wait().unwrap();
        assert!(!status.success());
        assert!(wait_dead(grandchild));
    }

    #[test]
    fn dropping_the_handle_kills_the_tree() {
        let (c, grandchild) = spawn_with_grandchild();
        drop(c);
        assert!(wait_dead(grandchild), "the grandchild survived the drop");
    }

    #[test]
    fn a_finished_child_reports_its_status() {
        let mut c = TreeChild::spawn(Command::new("sh").args(["-c", "exit 7"])).unwrap();
        assert_eq!(c.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn spawn_piped_stdin_round_trips_io_and_tears_down_grandchildren() {
        use std::io::{Read, Write};

        let mut c = TreeChild::spawn_piped_stdin(&mut Command::new("cat")).unwrap();
        {
            let mut stdin = c.take_stdin().expect("piped stdin");
            stdin.write_all(b"hello-tree").unwrap();
        }
        let mut out = String::new();
        c.take_stdout().unwrap().read_to_string(&mut out).unwrap();
        assert!(c.wait().unwrap().success());
        assert_eq!(out, "hello-tree");

        let mut hanging = TreeChild::spawn_piped_stdin(
            Command::new("sh").args(["-c", "sleep 300 & echo $!; wait"]),
        )
        .unwrap();
        drop(hanging.take_stdin());
        let mut line = String::new();
        BufReader::new(hanging.take_stdout().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: i32 = line.trim().parse().unwrap();
        assert!(alive(grandchild));
        hanging.kill_tree();
        hanging.wait().unwrap();
        assert!(wait_dead(grandchild), "grandchild survived kill_tree");
    }
}
