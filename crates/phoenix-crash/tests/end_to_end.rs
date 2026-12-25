//! The whole path in one process: a panic, the file on disk and the request a server receives.
//! One test, because the panic hook and the reporter are global to the process.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use phoenix_crash::{Component, Config, Dsn};

const PRIVATE: &[&str] = &[
    "Private Trip",
    "mika",
    "beach-sunset.png",
    "secret-tag",
    "a personal note",
    "nas.tailnet.example",
    "tok_9f8e7d6c",
    "plugin-thread-name",
];

/// A local server that hands every request it gets to the test and answers with `status`.
fn server(status: Arc<AtomicU16>) -> (u16, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = tx.send(read_request(stream, status.load(Ordering::SeqCst)));
        }
    });
    (port, rx)
}

fn read_request(mut stream: TcpStream, status: u16) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        raw.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
            head.lines()
                .filter_map(|line| line.split_once(": "))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, len)| len.parse::<usize>().ok())
                .is_some_and(|len| body.len() >= len)
        });
        if n == 0 || complete {
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Status\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            return text;
        }
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_panic_is_reported_only_with_consent_and_without_library_contents() {
    let dir = tempfile::Builder::new()
        .prefix("mika-Private Trip-")
        .tempdir()
        .unwrap();
    let user = dir.path().to_path_buf();
    let reports = user.join("crash-reports");
    let answer = Arc::new(AtomicU16::new(200));
    let (port, requests) = server(Arc::clone(&answer));
    // Keep the expected panics out of the test output.
    std::panic::set_hook(Box::new(|_| {}));
    phoenix_crash::install_with(Config {
        component: Component::Daemon,
        dsn: Dsn::parse(&format!("http://publickey@127.0.0.1:{port}/42")).unwrap(),
        user_dir: user.clone(),
    });

    let crash = |f: fn(String)| {
        let private = PRIVATE.join(" ");
        std::thread::Builder::new()
            .name("plugin-thread-name".into())
            .spawn(move || f(private))
            .unwrap()
            .join()
            .unwrap_err();
    };

    // Not asked yet, and switched off: nothing is written or sent.
    crash(|private| panic!("cannot open {private}"));
    phoenix_crash::set_consent(&user, false).unwrap();
    crash(|private| panic!("cannot open {private}"));
    assert!(!reports.exists());
    assert!(requests.recv_timeout(Duration::from_millis(300)).is_err());

    // Switched on: one request, holding none of the private words.
    phoenix_crash::set_consent(&user, true).unwrap();
    crash(|private| {
        std::hint::black_box(Err::<(), _>(std::io::Error::other(private))).unwrap();
    });
    let request = requests.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(request.starts_with("POST /api/42/envelope/ "), "{request}");
    assert!(request.contains("sentry_key=publickey"), "{request}");
    assert!(request.contains("called `Result::unwrap()`"), "{request}");
    assert!(request.contains("tests/end_to_end.rs"), "{request}");
    for word in PRIVATE {
        assert!(!request.contains(word), "{word} leaked: {request}");
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if home.len() > 1 {
        assert!(!request.contains(&home), "home folder leaked: {request}");
    }
    wait_until("the report is marked as sent", || {
        let names: Vec<_> = std::fs::read_dir(&reports)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        names.len() == 1 && names[0].extension().is_some_and(|kind| kind == "sent")
    });
    for entry in std::fs::read_dir(&reports).unwrap() {
        let saved = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for word in PRIVATE {
            assert!(!saved.contains(word), "{word} on disk: {saved}");
        }
    }

    // The same place again is not reported twice; another one is.
    for _ in 0..3 {
        crash(|private| panic!("cannot open {private}"));
    }
    let request = requests.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(request.contains("[message withheld]"), "{request}");
    for word in PRIVATE {
        assert!(!request.contains(word), "{word} leaked: {request}");
    }
    assert!(requests.recv_timeout(Duration::from_millis(300)).is_err());

    // `expect` on an `Option` with a message made at run time.
    crash(|private| std::hint::black_box(None::<()>).expect(&private));
    let request = requests.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(request.contains("[message withheld]"), "{request}");
    for word in PRIVATE {
        assert!(!request.contains(word), "{word} leaked: {request}");
    }

    // Switched off: silent again, and nothing stays on disk.
    phoenix_crash::set_consent(&user, false).unwrap();
    crash(|_| panic!("a literal message"));
    assert!(requests.recv_timeout(Duration::from_millis(300)).is_err());
    wait_until("the reports are deleted", || !reports.exists());

    // A server that is down keeps the report for later instead of losing it.
    phoenix_crash::set_consent(&user, true).unwrap();
    answer.store(500, Ordering::SeqCst);
    crash(|_| panic!("another literal message"));
    let request = requests.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(request.contains("another literal message"), "{request}");
    answer.store(200, Ordering::SeqCst);
    crash(|_| panic!("a third literal message"));
    let mut later = String::new();
    wait_until("both reports arrive", || {
        later.extend(requests.try_iter());
        later.contains("another literal message") && later.contains("a third literal message")
    });
}
