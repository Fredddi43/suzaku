//! What a crash report holds.
//!
//! A report is built from an allowlist, not by searching free text for secrets: a tag, a note or
//! a file name looks like any other word, so no filter could find them all. Everything here comes
//! from the program itself (its source locations, function names, version and platform). The one
//! free-form part of a panic, its message, is only kept when it is a string literal from the
//! source or matches a known standard-library message; otherwise it is withheld and the source
//! location says which panic it was.

use std::panic::PanicHookInfo;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Sent in place of a panic message that could hold library content.
pub const WITHHELD: &str = "[message withheld]";

const UNKNOWN: &str = "<unknown>";
const MAX_FUNCTIONS: usize = 64;
const MAX_NAME: usize = 300;

/// Which program crashed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Component {
    Desktop,
    Daemon,
}

/// One crash, as stored on disk until it is sent. These fields are all that ever leaves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// Random id of this report, so a retry is not counted twice. Not tied to the install.
    pub id: String,
    /// Unix time in seconds.
    pub at: u64,
    pub component: Component,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub message: String,
    /// Source file of the panic, relative to its crate or workspace.
    pub file: String,
    pub line: u32,
    /// Function names on the stack, innermost first.
    pub functions: Vec<String>,
}

impl Report {
    /// `None` when no random id can be made.
    pub(crate) fn from_panic(
        component: Component,
        info: &PanicHookInfo<'_>,
        backtrace: &str,
    ) -> Option<Self> {
        let payload = info.payload();
        let message = if let Some(literal) = payload.downcast_ref::<&'static str>() {
            clip(literal)
        } else if let Some(formatted) = payload.downcast_ref::<String>() {
            safe_message(formatted)
        } else {
            WITHHELD.to_string()
        };
        let (file, line) = info.location().map_or((UNKNOWN.to_string(), 0), |at| {
            (source_path(at.file()), at.line())
        });
        Some(Self {
            id: random_id()?,
            at: now(),
            component,
            version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            message,
            file,
            line,
            functions: functions(backtrace),
        })
    }

    /// The same place in the same version of the same program.
    pub(crate) fn same_crash(&self, other: &Self) -> bool {
        (self.component, &self.version, &self.file, self.line)
            == (other.component, &other.version, &other.file, other.line)
    }

    pub(crate) fn older_than(&self, secs: u64) -> bool {
        now().saturating_sub(self.at) > secs
    }

    /// The Sentry event. No user, host name, IP address, thread name, breadcrumb or environment.
    pub(crate) fn event(&self) -> Value {
        // `error` and no `handled`: the hook cannot tell whether a caller survives the panic.
        // Sentry wants the innermost frame last. The panic's own source location goes on that
        // frame, which also keeps grouping useful in builds without symbols.
        let mut frames: Vec<Value> = self
            .functions
            .iter()
            .skip(1)
            .rev()
            .map(|name| json!({ "function": name, "in_app": in_app(name) }))
            .collect();
        let innermost = self.functions.first().map_or(UNKNOWN, String::as_str);
        frames.push(json!({
            "function": innermost,
            "filename": self.file,
            "lineno": self.line,
            "in_app": true,
        }));
        json!({
            "event_id": self.id,
            "timestamp": self.at,
            "platform": "other",
            "level": "error",
            "release": format!("suzaku@{}", self.version),
            "environment": if cfg!(debug_assertions) { "development" } else { "production" },
            "tags": { "component": self.component, "arch": self.arch },
            "contexts": { "os": { "name": self.os } },
            "sdk": {
                "name": "suzaku.crash",
                "version": env!("CARGO_PKG_VERSION"),
                "settings": { "infer_ip": "never" },
            },
            "exception": { "values": [{
                "type": "panic",
                "value": self.message,
                "mechanism": { "type": "panic" },
                "stacktrace": { "frames": frames },
            }] },
        })
    }

    /// The request body: a Sentry envelope with this one event.
    pub(crate) fn envelope(&self) -> String {
        let event = self.event().to_string();
        format!(
            "{}\n{}\n{event}\n",
            json!({ "event_id": self.id }),
            json!({ "type": "event", "length": event.len() }),
        )
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn random_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    // Sentry asks for a UUID version 4.
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_NAME).collect()
}

/// Standard-library messages that only hold numbers (`#`).
const NUMERIC_MESSAGES: &[&str] = &[
    "index out of bounds: the len is # but the index is #",
    "range start index # out of range for slice of length #",
    "range end index # out of range for slice of length #",
    "slice index starts at # but ends at #",
    "source slice length (#) does not match destination slice length (#)",
    "copy_from_slice: source slice length (#) does not match destination slice length (#)",
    "insertion index (is #) should be <= len (is #)",
    "removal index (is #) should be < len (is #)",
    "swap_remove index (is #) should be < len (is #)",
];

/// Standard-library messages that go on with values: only this start of them is kept.
const MESSAGE_STARTS: &[&str] = &[
    "called `Result::unwrap()` on an `Err` value",
    "called `Result::unwrap_err()` on an `Ok` value",
    "assertion `left == right` failed",
    "assertion `left != right` failed",
    "RefCell already borrowed",
    "RefCell already mutably borrowed",
];

/// The part of a formatted panic message that cannot hold library content.
fn safe_message(message: &str) -> String {
    if NUMERIC_MESSAGES
        .iter()
        .any(|template| matches_template(template, message))
    {
        return message.to_string();
    }
    MESSAGE_STARTS
        .iter()
        .find(|start| message.starts_with(**start))
        .map_or_else(
            || WITHHELD.to_string(),
            |start| format!("{start} {WITHHELD}"),
        )
}

/// Whether `message` is exactly `template` with a decimal number for each `#`.
fn matches_template(template: &str, message: &str) -> bool {
    let mut parts = template.split('#');
    let Some(mut rest) = parts.next().and_then(|first| message.strip_prefix(first)) else {
        return false;
    };
    for part in parts {
        let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if tail.len() == rest.len() {
            return false;
        }
        let Some(next) = tail.strip_prefix(part) else {
            return false;
        };
        rest = next;
    }
    rest.is_empty()
}

/// A compiled-in source path without the build machine's directories, which would name the
/// account of somebody who built Suzaku themselves.
fn source_path(raw: &str) -> String {
    let path = raw.replace('\\', "/");
    // `<cargo home>/registry/src/<index>/<crate>/src/…`
    if let Some((_, rest)) = path.split_once("/registry/src/")
        && let Some((_, in_crate)) = rest.split_once('/')
    {
        return clip(in_crate);
    }
    for marker in ["/git/checkouts/", "/lib/rustlib/src/rust/"] {
        if let Some((_, rest)) = path.split_once(marker) {
            return clip(rest);
        }
    }
    // `/rustc/<commit>/library/…`
    if let Some(rest) = path.strip_prefix("/rustc/")
        && let Some((_, in_std)) = rest.split_once('/')
    {
        return clip(in_std);
    }
    let relative = !path.starts_with('/') && !path.contains(':') && !path.contains("..");
    if relative {
        return clip(&path);
    }
    clip(path.rsplit('/').next().unwrap_or(UNKNOWN))
}

/// Function names from the text of a [`std::backtrace::Backtrace`], innermost first, without the
/// panic machinery on top. The `at <path>` lines are dropped: they hold build paths.
fn functions(backtrace: &str) -> Vec<String> {
    backtrace
        .lines()
        .filter_map(|line| {
            let (index, name) = line.trim_start().split_once(": ")?;
            index
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| function_name(name))
        })
        .skip_while(|name| is_panic_machinery(name))
        .take(MAX_FUNCTIONS)
        .collect()
}

/// A symbol name, or [`UNKNOWN`] when it has a character no symbol needs (a path separator).
fn function_name(raw: &str) -> String {
    let name = raw.trim();
    let name = match name.rsplit_once("::h") {
        Some((head, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            head
        }
        _ => name,
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || "_:<>{}#&*[](),;=+-'. $@!~".contains(c);
    if name.is_empty() || !name.chars().all(plain) {
        return UNKNOWN.to_string();
    }
    clip(name)
}

fn is_panic_machinery(name: &str) -> bool {
    let name = name.trim_start_matches('<');
    [
        "std::backtrace",
        "std::panicking",
        "std::sys::backtrace",
        "core::panicking",
        "core::option::",
        "core::result::",
        "core::slice::index",
        "core::ops::function",
        "alloc::boxed::Box",
        "usize as core::slice::index",
        "rust_begin_unwind",
        "__rustc",
        "phoenix_crash::",
    ]
    .iter()
    .any(|start| name.starts_with(start))
}

fn in_app(name: &str) -> bool {
    name.contains("phoenix") || name.contains("suzaku")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_with_values_are_withheld() {
        for (message, kept) in [
            (
                "index out of bounds: the len is 3 but the index is 7",
                "index out of bounds: the len is 3 but the index is 7",
            ),
            (
                "called `Result::unwrap()` on an `Err` value: Os { path: \"/home/mika/Private.library\" }",
                "called `Result::unwrap()` on an `Err` value [message withheld]",
            ),
            (
                "assertion `left == right` failed: beach trip\n  left: \"secret-tag\"",
                "assertion `left == right` failed [message withheld]",
            ),
            ("no such folder: Holiday 2026", WITHHELD),
            (
                "byte index 4 is not a char boundary; it is inside 'é' of `café.png`",
                WITHHELD,
            ),
            (
                "index out of bounds: the len is 3 but the index is 7 in Holiday",
                WITHHELD,
            ),
            (
                "index out of bounds: the len is x but the index is 7",
                WITHHELD,
            ),
        ] {
            assert_eq!(safe_message(message), kept);
        }
    }

    #[test]
    fn source_paths_lose_the_build_machine() {
        for (raw, kept) in [
            ("crates/phoenixd/src/api.rs", "crates/phoenixd/src/api.rs"),
            (r"crates\phoenixd\src\api.rs", "crates/phoenixd/src/api.rs"),
            (
                "/home/mika/.cargo/registry/src/index.crates.io-1949cf8c/image-0.25.1/src/png.rs",
                "image-0.25.1/src/png.rs",
            ),
            (
                r"C:\Users\Mika\.cargo\registry\src\index.crates.io-1949cf8c\image-0.25.1\src\png.rs",
                "image-0.25.1/src/png.rs",
            ),
            (
                "/home/mika/.cargo/git/checkouts/rune-1a2b/fa6790b/src/app.rs",
                "rune-1a2b/fa6790b/src/app.rs",
            ),
            (
                "/rustc/59807616e/library/core/src/option.rs",
                "library/core/src/option.rs",
            ),
            (
                "/home/mika/.rustup/toolchains/stable/lib/rustlib/src/rust/library/std/src/x.rs",
                "library/std/src/x.rs",
            ),
            ("/home/mika/dev/phoenix/crates/x/src/lib.rs", "lib.rs"),
            (r"D:\mika\x\main.rs", "main.rs"),
            ("../mika/main.rs", "main.rs"),
        ] {
            assert_eq!(source_path(raw), kept, "{raw}");
        }
    }

    #[test]
    fn only_function_names_are_taken_from_a_backtrace() {
        let text = "   0: std::backtrace::Backtrace::create\n             at /rustc/x/library/std/src/backtrace.rs:331:13\n   1: phoenix_crash::capture\n   2: core::panicking::panic_fmt\n   3: phoenixd::api::list_items::h0123456789abcdef\n             at /home/mika/phoenix/crates/phoenixd/src/api.rs:10:5\n   4: odd /home/mika/Private.library\n   5: std::panicking::try\n";
        assert_eq!(
            functions(text),
            ["phoenixd::api::list_items", UNKNOWN, "std::panicking::try"]
        );
    }

    #[test]
    fn an_event_holds_the_allowlisted_fields_only() {
        let report = Report {
            id: "0".repeat(32),
            at: 5,
            component: Component::Daemon,
            version: "1.2.3".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            message: WITHHELD.into(),
            file: "crates/phoenixd/src/api.rs".into(),
            line: 12,
            functions: vec!["phoenixd::inner".into(), "std::outer".into()],
        };
        let event = report.event();
        let mut keys: Vec<_> = event.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "contexts",
                "environment",
                "event_id",
                "exception",
                "level",
                "platform",
                "release",
                "sdk",
                "tags",
                "timestamp"
            ]
        );
        assert_eq!(event["release"], "suzaku@1.2.3");
        assert_eq!(event["tags"]["component"], "daemon");
        let frames = &event["exception"]["values"][0]["stacktrace"]["frames"];
        assert_eq!(frames[0]["function"], "std::outer");
        assert_eq!(frames[1]["function"], "phoenixd::inner");
        assert_eq!(frames[1]["lineno"], 12);

        let envelope = report.envelope();
        let lines: Vec<&str> = envelope.lines().collect();
        assert_eq!(lines.len(), 3);
        let header: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(header["length"], lines[2].len());
    }
}
