//! Subprocess checks for `suzakud`'s cross-platform logging and single-instance exit.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_log_line(log_path: &Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(contents) = std::fs::read_to_string(log_path)
            && contents.contains(needle)
        {
            return contents;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?} in {}",
            log_path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Mirrors `phoenix-desktop`'s `spawn_daemon_if_needed`: `--no-tray` with null stdio must write
/// to `<data_dir>/suzakud.log` on every platform instead of discarding logs.
#[test]
fn detached_no_tray_daemon_writes_suzakud_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("suzaku.db");
    let data_dir = dir.path().join("runtime");

    let child = Command::new(env!("CARGO_BIN_EXE_suzakud"))
        .arg("--no-tray")
        .arg("--db")
        .arg(&db)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn suzakud");
    let _guard = ChildGuard(child);

    let log_path = data_dir.join("suzakud.log");
    let log = wait_for_log_line(&log_path, "starting suzakud", Duration::from_secs(10));
    assert!(log.contains("starting suzakud"), "unexpected log: {log}");
}

/// `--foreground` keeps logs on stderr and does not create `suzakud.log`, even when stderr is
/// piped rather than a terminal.
#[test]
fn foreground_daemon_logs_to_stderr_without_creating_log_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("suzaku.db");
    let data_dir = dir.path().join("runtime");

    let child = Command::new(env!("CARGO_BIN_EXE_suzakud"))
        .arg("--foreground")
        .arg("--db")
        .arg(&db)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn suzakud --foreground");
    let mut guard = ChildGuard(child);

    // Wait for the startup log line directly on stderr so we never SIGKILL the process before
    // `tracing_subscriber` flushes it.
    let stderr_pipe = guard.0.stderr.take().expect("piped stderr");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for line in BufReader::new(stderr_pipe).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut captured = Vec::new();
    let mut saw_startup = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                let matched = line.contains("starting suzakud");
                captured.push(line);
                if matched {
                    saw_startup = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }

    assert!(
        saw_startup,
        "expected startup log on stderr, got: {captured:?}"
    );
    assert!(
        !data_dir.join("suzakud.log").exists(),
        "--foreground must not create suzakud.log"
    );
}

/// On macOS and Linux, a second plain background `suzakud` for the same user exits quietly with
/// status 0 instead of failing on lock/port contention.
#[cfg(not(windows))]
#[test]
fn second_background_daemon_exits_quietly_on_unix() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let xdg = dir.path().join("xdg");
    let data1 = dir.path().join("run1");
    let data2 = dir.path().join("run2");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&xdg).expect("xdg");

    let first = Command::new(env!("CARGO_BIN_EXE_suzakud"))
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg)
        .arg("--db")
        .arg(data1.join("suzaku.db"))
        .arg("--data-dir")
        .arg(&data1)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn first suzakud");
    let _first_guard = ChildGuard(first);

    wait_for_log_line(
        &data1.join("suzakud.log"),
        "starting suzakud",
        Duration::from_secs(10),
    );

    let second = Command::new(env!("CARGO_BIN_EXE_suzakud"))
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg)
        .arg("--db")
        .arg(data2.join("suzaku.db"))
        .arg("--data-dir")
        .arg(&data2)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .stdin(Stdio::null())
        .output()
        .expect("run second suzakud");

    assert!(
        second.status.success(),
        "second background instance should exit 0, got {:?} (stderr: {})",
        second.status,
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        second.stderr.is_empty(),
        "detached duplicate instance should exit quietly, got stderr: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        !data2.join("suzakud.log").exists(),
        "duplicate instance should exit before creating a second log file"
    );
}

/// Kills the background server a test did not start itself, so a failing test never leaves a
/// server running. The pid comes from the stdio client's "started … (pid N)" stderr line, printed
/// as soon as it spawns the server, or else from the server's own `pid=` start-up log line.
struct SpawnedServerGuard {
    pid: std::sync::Arc<std::sync::Mutex<Option<u32>>>,
    log: std::path::PathBuf,
}

impl SpawnedServerGuard {
    fn pid(&self) -> Option<u32> {
        if let Some(pid) = *self.pid.lock().unwrap_or_else(|e| e.into_inner()) {
            return Some(pid);
        }
        let log = std::fs::read_to_string(&self.log).ok()?;
        let line = log.lines().find(|l| l.contains("starting suzakud"))?;
        let field = line
            .split_whitespace()
            .find_map(|w| w.strip_prefix("pid="))?;
        field.parse().ok()
    }
}

impl Drop for SpawnedServerGuard {
    fn drop(&mut self) {
        // The stderr reader may still be on its way to the pid line.
        let deadline = Instant::now() + Duration::from_secs(2);
        let pid = loop {
            if let Some(pid) = self.pid() {
                break pid;
            }
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let _ = if cfg!(windows) {
            Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .output()
        } else {
            Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .output()
        };
    }
}

/// The pid in the stdio client's "started Suzaku's background server (pid N)" line.
fn spawned_pid(line: &str) -> Option<u32> {
    let rest = line.split("(pid ").nth(1)?;
    rest.split(')').next()?.trim().parse().ok()
}

/// `GET /health` on the loopback port answers `200`.
fn health_ok(port: u16) -> bool {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let request = format!("GET /health HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    raw.lines()
        .next()
        .is_some_and(|l| l.split_whitespace().nth(1) == Some("200"))
}

/// An MCP client that starts before Suzaku (e.g. at login) must not lock Suzaku out: with no
/// server running, `--mcp-stdio` starts the background server detached, answers through it, and
/// leaves it running after the client quits, so Suzaku Desktop finds a server instead of a
/// library this client holds.
#[test]
fn mcp_stdio_starts_the_background_server_and_leaves_it_running() {
    use std::io::{BufRead, BufReader, Write};

    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let data_dir = dir.path().join("runtime");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    std::fs::write(
        data_dir.join("server.json"),
        format!(r#"{{"port":{port}}}"#),
    )
    .expect("server.json");
    let server_pid = std::sync::Arc::new(std::sync::Mutex::new(None));
    let _server = SpawnedServerGuard {
        pid: std::sync::Arc::clone(&server_pid),
        log: data_dir.join("suzakud.log"),
    };

    let mut client = Command::new(env!("CARGO_BIN_EXE_suzakud"))
        .env("HOME", &home)
        .env("XDG_DATA_HOME", home.join("xdg"))
        .env("LOCALAPPDATA", home.join("appdata"))
        .arg("--mcp-stdio")
        .arg("--db")
        .arg(dir.path().join("suzaku.db"))
        .arg("--data-dir")
        .arg(&data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn suzakud --mcp-stdio");
    let mut stdin = client.stdin.take().expect("stdin");
    let stdout = client.stdout.take().expect("stdout");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // Collects the client's stderr and learns the server's pid the moment it is spawned. The
    // reader ends only when every write end of the pipe is closed: the server must not hold one.
    let stderr = client.stderr.take().expect("stderr");
    let stderr_text = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let (stderr_done_tx, stderr_done) = std::sync::mpsc::channel::<()>();
    {
        let stderr_text = std::sync::Arc::clone(&stderr_text);
        let server_pid = std::sync::Arc::clone(&server_pid);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(pid) = spawned_pid(&line) {
                    *server_pid.lock().unwrap() = Some(pid);
                }
                let mut text = stderr_text.lock().unwrap();
                text.push_str(&line);
                text.push('\n');
            }
            let _ = stderr_done_tx.send(());
        });
    }
    let mut client = ChildGuard(client);

    // A loaded machine can take longer than the stdio server's start-up wait; it then answers
    // "still starting" without opening the library, and the next request finds the server.
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut id = 0;
    let reply = loop {
        id += 1;
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize","params":{{}}}}"#
        )
        .expect("write initialize");
        stdin.flush().expect("flush");
        let reply = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("an initialize reply");
        let reply: serde_json::Value = serde_json::from_str(&reply).expect("JSON-RPC reply");
        let starting = reply["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("still starting"));
        if !starting || Instant::now() >= deadline {
            break reply;
        }
    };
    assert_eq!(
        reply["result"]["serverInfo"]["name"], "suzaku-mcp",
        "{reply}"
    );

    let log = wait_for_log_line(
        &data_dir.join("suzakud.log"),
        "starting suzakud",
        Duration::from_secs(30),
    );
    assert!(
        log.contains(&format!("listen=127.0.0.1:{port}")),
        "the background server listens on the configured port: {log}"
    );
    assert!(
        data_dir.join("rpc.token").is_file(),
        "the background server wrote its token"
    );

    // The client quits: the server it started keeps running, holding the library, so Suzaku
    // Desktop finds it instead of a lock left by this client.
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = client.0.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "the stdio client did not exit");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "stdio client exit: {status:?}");
    // The client is gone; its stdio pipes must close although the server it started runs on (on
    // Windows the server would otherwise inherit them and the MCP host would never see EOF).
    assert!(
        stderr_done.recv_timeout(Duration::from_secs(30)).is_ok(),
        "the background server holds the client's stderr pipe open"
    );
    assert!(
        matches!(
            rx.recv_timeout(Duration::from_secs(30)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ),
        "the background server holds the client's stdout pipe open"
    );
    let stderr = stderr_text.lock().unwrap().clone();
    assert!(
        server_pid.lock().unwrap().is_some(),
        "the client reports the server's pid: {stderr}"
    );
    assert!(
        stderr.contains("started Suzaku's background server"),
        "stderr: {stderr}"
    );
    assert!(health_ok(port), "the background server outlives the client");
    assert!(
        phoenix_db::WriterLock::acquire(dir.path().join("suzaku.db")).is_err(),
        "the background server, not the client, holds the library"
    );
}

/// Switching libraries changes the copied --db but keeps the runtime directory and port.
#[test]
fn mcp_stdio_refuses_a_running_server_for_another_library() {
    use std::io::Write;

    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("runtime");
    std::fs::create_dir(&data_dir).unwrap();
    let a = dir.path().join("a.db");
    let b = dir.path().join("b.db");
    drop(phoenix_db::PhoenixDb::open(&b).expect("create library B"));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        data_dir.join("server.json"),
        format!(r#"{{"port":{port}}}"#),
    )
    .unwrap();

    let command = |db: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_suzakud"));
        cmd.env("HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path().join("xdg"))
            .env("LOCALAPPDATA", dir.path().join("appdata"))
            .env_remove("SUZAKUD_AUTH_TOKEN")
            .env_remove("PHOENIXD_AUTH_TOKEN")
            .arg("--db")
            .arg(db)
            .arg("--data-dir")
            .arg(&data_dir);
        cmd
    };
    let _server = ChildGuard(
        command(&a)
            .arg("--no-tray")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for_log_line(
        &data_dir.join("suzakud.log"),
        "starting suzakud",
        Duration::from_secs(30),
    );

    let request = |db: &Path| {
        let mut client = command(db)
            .arg("--mcp-stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            client.stdin.take().unwrap(),
            r#"{{"jsonrpc":"2.0","id":42,"method":"tools/list"}}"#
        )
        .unwrap();
        let output = client.wait_with_output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let reply = request(&b);
    assert_eq!(reply["id"], 42);
    assert_eq!(reply["error"]["code"], -32000, "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("library")
    );
    assert!(request(&a)["result"]["tools"].is_array());

    // An older daemon has no identity file. The matching path alone is insufficient.
    std::fs::remove_file(data_dir.join("rpc.library")).unwrap();
    assert_eq!(request(&a)["error"]["code"], -32000);
}
