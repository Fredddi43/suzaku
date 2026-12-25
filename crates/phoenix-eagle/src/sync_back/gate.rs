//! Is Eagle using this library right now? Eagle rewrites `metadata.json` and `mtime.json` from
//! its memory without an atomic swap. A failed process check must stop the
//! writer too. A preview can still explain why it cannot be applied.

use std::io;
use std::path::Path;
use std::time::Duration;

/// What to check.
#[derive(Debug, Clone)]
pub struct GateOptions {
    /// Eagle's local web API port; a listener there means Eagle is running.
    pub api_port: u16,
    pub probe_api: bool,
    pub probe_processes: bool,
    /// A library file written this recently means something is still writing it.
    pub recent_write: Duration,
}

impl Default for GateOptions {
    fn default() -> Self {
        Self {
            api_port: 41595,
            probe_api: true,
            probe_processes: true,
            recent_write: Duration::from_secs(10),
        }
    }
}

impl GateOptions {
    /// Checks nothing (for callers that have established it, and tests).
    pub fn disabled() -> Self {
        Self {
            api_port: 0,
            probe_api: false,
            probe_processes: false,
            recent_write: Duration::ZERO,
        }
    }
}

/// Why Eagle may be using the library at `root`, or `None` when nothing says so.
pub fn eagle_in_use(root: &Path, opts: &GateOptions) -> Option<String> {
    if opts.probe_processes {
        match eagle_process_running() {
            Ok(Some(found)) => {
                return Some(format!("Eagle is running ({found}). Quit Eagle first."));
            }
            Ok(None) => {}
            Err(e) => {
                return Some(format!(
                    "Could not check whether Eagle is running ({e}). Retry before syncing."
                ));
            }
        }
    }
    if opts.probe_api && opts.api_port != 0 {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], opts.api_port));
        // The listener is an additional positive signal. On Windows a
        // closed loopback port can take longer than the probe to refuse.
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
            return Some(format!(
                "Eagle's local API is answering on port {}. Quit Eagle first.",
                opts.api_port
            ));
        }
    }
    if !opts.recent_write.is_zero() {
        for name in ["metadata.json", "mtime.json"] {
            let age = match std::fs::metadata(root.join(name)).and_then(|m| m.modified()) {
                Ok(t) => t.elapsed().unwrap_or_default(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Some(format!(
                        "Could not check {name} ({e}). Retry before syncing."
                    ));
                }
            };
            if age < opts.recent_write {
                return Some(format!(
                    "{name} was written {} s ago, so something is still writing this library. Wait a moment, or quit Eagle.",
                    age.as_secs()
                ));
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn eagle_process_running() -> io::Result<Option<String>> {
    check_proc(Path::new("/proc"))
}

#[cfg(target_os = "linux")]
fn check_proc(root: &Path) -> io::Result<Option<String>> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata(root.join("self"))?.uid();
    let mut inspected = false;
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let comm = match std::fs::read(entry.path().join("comm")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue, // process exited
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => match entry.metadata() {
                Ok(meta) if meta.uid() != uid => continue, // restricted /proc
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                _ => return Err(e),
            },
            Err(e) => return Err(e),
        };
        inspected = true;
        if comm.trim_ascii().eq_ignore_ascii_case(b"eagle") {
            return Ok(Some(format!("process {}", name.to_string_lossy())));
        }
    }
    if !inspected {
        return Err(io::Error::other("no readable process list"));
    }
    Ok(None)
}

#[cfg(windows)]
fn eagle_process_running() -> io::Result<Option<String>> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Unfiltered CSV gives a positive indication that enumeration worked,
    // independent of the language used for the "no matches" message.
    let system =
        std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("missing SystemRoot"))?;
    let out = std::process::Command::new(Path::new(&system).join("System32/tasklist.exe"))
        .args(["/NH", "/FO", "CSV"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    check_tasklist(out.status.success(), &out.stdout)
}

#[cfg(any(windows, test))]
fn check_tasklist(success: bool, csv: &[u8]) -> io::Result<Option<String>> {
    if !success {
        return Err(io::Error::other("tasklist failed"));
    }
    let mut inspected = false;
    for line in String::from_utf8_lossy(csv)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        let Some((name, _)) = line.strip_prefix('"').and_then(|s| s.split_once("\",\"")) else {
            return Err(io::Error::other("unexpected tasklist response"));
        };
        inspected = true;
        if name.eq_ignore_ascii_case("Eagle.exe") {
            return Ok(Some(name.to_owned()));
        }
    }
    if !inspected {
        return Err(io::Error::other("empty tasklist response"));
    }
    Ok(None)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn eagle_process_running() -> io::Result<Option<String>> {
    let status = std::process::Command::new("/usr/bin/pgrep")
        .args(["-ix", "Eagle"])
        .output()?
        .status;
    check_pgrep(status.code())
}

#[cfg(any(not(any(target_os = "linux", windows)), test))]
fn check_pgrep(code: Option<i32>) -> io::Result<Option<String>> {
    match code {
        Some(0) => Ok(Some("Eagle".to_owned())),
        Some(1) => Ok(None),
        _ => Err(io::Error::other("pgrep failed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_or_empty_process_checks_are_distinct_from_no_matches() {
        let processes = b"\"One.exe\",\"31\",\"Console\"\r\n\"EAGLE.exe\",\"32\",\"Console\"\r\n";
        assert!(check_tasklist(true, processes).unwrap().is_some());
        assert!(
            check_tasklist(true, b"\"NotEagle.exe\",\"42\"")
                .unwrap()
                .is_none()
        );
        assert!(check_tasklist(false, processes).is_err());
        assert!(check_tasklist(true, b" \r\n").is_err());
        assert!(check_tasklist(true, b"ERROR: tasklist unavailable").is_err());
        assert!(check_pgrep(Some(0)).unwrap().is_some());
        assert!(check_pgrep(Some(1)).unwrap().is_none());
        assert!(check_pgrep(Some(2)).is_err());
        assert!(check_pgrep(None).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_handles_process_exit_and_refuses_a_broken_enumerator() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(check_proc(root).is_err());
        for name in ["self", "1", "2"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        assert!(check_proc(root).is_err());
        std::fs::write(root.join("1/comm"), b"other\xff\n").unwrap();
        assert_eq!(check_proc(root).unwrap(), None);
        std::fs::write(root.join("2/comm"), b"Eagle\n").unwrap();
        assert_eq!(check_proc(root).unwrap().as_deref(), Some("process 2"));
    }

    #[test]
    fn a_listener_on_the_api_port_or_a_fresh_write_refuses_and_a_quiet_library_does_not() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("metadata.json"), b"{}").unwrap();
        let quiet = GateOptions {
            probe_processes: false,
            recent_write: Duration::ZERO,
            api_port: 0,
            probe_api: false,
        };
        assert_eq!(eagle_in_use(dir.path(), &quiet), None);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = GateOptions {
            api_port: listener.local_addr().unwrap().port(),
            probe_api: true,
            ..quiet.clone()
        };
        assert!(
            eagle_in_use(dir.path(), &api)
                .unwrap()
                .contains("local API")
        );
        drop(listener);
        assert_eq!(
            eagle_in_use(dir.path(), &api),
            None,
            "nothing listens any more"
        );

        let recent = GateOptions {
            recent_write: Duration::from_secs(60),
            ..quiet
        };
        assert!(
            eagle_in_use(dir.path(), &recent)
                .unwrap()
                .contains("metadata.json")
        );
    }
}
