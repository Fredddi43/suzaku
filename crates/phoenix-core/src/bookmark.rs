//! Bounded, safe parser and validator for Eagle-style `.url` internet shortcut files.
//!
//! Only `http://` and `https://` targets are accepted. Every other scheme (`file://`,
//! `javascript:`, `cmd:`, `data:`, etc.), symlinks, and oversized files are rejected before any
//! preview or browser launch occurs.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Maximum `.url` shortcut file size accepted by the parser (64 KiB).
pub const MAX_URL_FILE_BYTES: u64 = 64 * 1024;

/// Maximum accepted URL length inside a `.url` shortcut (8 KiB).
pub const MAX_BOOKMARK_URL_BYTES: usize = 8 * 1024;

/// Returns `true` when `ext` denotes an internet shortcut (`.url`, case-insensitive).
#[inline]
pub fn is_url_ext(ext: &str) -> bool {
    ext.trim()
        .trim_start_matches('.')
        .eq_ignore_ascii_case("url")
}

/// Validated `http://` or `https://` bookmark extracted from a `.url` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBookmark {
    /// Canonicalized URL (`http://...` or `https://...`, scheme lowercased).
    pub url: String,
    /// Lowercased scheme (`"http"` or `"https"`).
    pub scheme: String,
    /// Lowercased host (or bracketed IPv6 literal) without port, e.g. `"example.com"`.
    pub host: String,
}

/// Reason a `.url` shortcut could not be parsed or was rejected for safety.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookmarkError {
    /// Target path is a symlink, which is refused for safety.
    Symlink,
    /// Target file exceeds [`MAX_URL_FILE_BYTES`].
    TooLarge,
    /// File could not be read or is not a regular file.
    Io(String),
    /// Shortcut did not contain a non-empty `URL=` entry under `[InternetShortcut]`.
    MissingUrl,
    /// Shortcut uses a scheme other than `http://` or `https://` (e.g. `file`, `javascript`).
    DisallowedScheme(String),
    /// Shortcut URL is malformed (control characters, missing/invalid host, bad port, etc.).
    InvalidUrl,
}

impl fmt::Display for BookmarkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Symlink => write!(f, "Bookmark shortcuts cannot follow symbolic links"),
            Self::TooLarge => write!(
                f,
                "Bookmark file exceeds the {} KiB safety limit",
                MAX_URL_FILE_BYTES / 1024
            ),
            Self::Io(msg) => write!(f, "Could not read bookmark file: {msg}"),
            Self::MissingUrl => write!(f, "Bookmark file has no URL entry"),
            Self::DisallowedScheme(scheme) => write!(
                f,
                "Blocked unsafe bookmark scheme \"{scheme}:\" — only http:// and https:// links are allowed"
            ),
            Self::InvalidUrl => write!(f, "Bookmark URL is malformed"),
        }
    }
}

impl std::error::Error for BookmarkError {}

/// Parses and validates an INI-style `.url` file from disk, rejecting symlinks and files larger
/// than [`MAX_URL_FILE_BYTES`].
pub fn parse_url_shortcut_file(path: &Path) -> Result<ParsedBookmark, BookmarkError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| BookmarkError::Io(e.to_string()))?;
    if meta.file_type().is_symlink() {
        return Err(BookmarkError::Symlink);
    }
    if !meta.is_file() {
        return Err(BookmarkError::Io("not a regular file".into()));
    }
    if meta.len() > MAX_URL_FILE_BYTES {
        return Err(BookmarkError::TooLarge);
    }

    let file = File::open(path).map_err(|e| BookmarkError::Io(e.to_string()))?;
    let opened_meta = file
        .metadata()
        .map_err(|e| BookmarkError::Io(e.to_string()))?;
    if !opened_meta.is_file() {
        return Err(BookmarkError::Io("not a regular file".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != opened_meta.dev() || meta.ino() != opened_meta.ino() {
            return Err(BookmarkError::Symlink);
        }
    }
    #[cfg(not(unix))]
    {
        let post_meta =
            std::fs::symlink_metadata(path).map_err(|e| BookmarkError::Io(e.to_string()))?;
        if post_meta.file_type().is_symlink() || !post_meta.is_file() {
            return Err(BookmarkError::Symlink);
        }
    }
    if opened_meta.len() > MAX_URL_FILE_BYTES {
        return Err(BookmarkError::TooLarge);
    }

    let cap = (opened_meta.len() as usize).min(MAX_URL_FILE_BYTES as usize);
    let mut buf = Vec::with_capacity(cap);
    file.take(MAX_URL_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| BookmarkError::Io(e.to_string()))?;
    if buf.len() as u64 > MAX_URL_FILE_BYTES {
        return Err(BookmarkError::TooLarge);
    }

    let text = String::from_utf8_lossy(&buf);
    parse_url_shortcut_str(&text)
}

/// Parses an INI-style `[InternetShortcut]` string and validates its `URL=` entry.
///
/// Accepts `\r\n` and `\n` line endings, optional UTF-8 BOM, blank lines, and `;` / `#` comments.
pub fn parse_url_shortcut_str(contents: &str) -> Result<ParsedBookmark, BookmarkError> {
    let body = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let mut in_internet_shortcut = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_internet_shortcut = section.eq_ignore_ascii_case("InternetShortcut");
            continue;
        }
        if !in_internet_shortcut {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("URL")
        {
            let value = value.trim();
            if value.is_empty() {
                return Err(BookmarkError::MissingUrl);
            }
            return validate_http_url(value);
        }
    }

    Err(BookmarkError::MissingUrl)
}

/// Validates that `raw` is a syntactically well-formed `http://` or `https://` URL.
///
/// Rejects every non-HTTP(S) scheme (`file:`, `javascript:`, `cmd:`, `data:`, `ftp:`, etc.),
/// embedded whitespace or control characters, userinfo (`@`) in the authority, backslashes in the
/// authority, empty or malformed hosts, and invalid ports.
pub fn validate_http_url(raw: &str) -> Result<ParsedBookmark, BookmarkError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_BOOKMARK_URL_BYTES {
        return Err(BookmarkError::InvalidUrl);
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\u{FFFD}')
    {
        return Err(BookmarkError::InvalidUrl);
    }

    let Some(colon) = trimmed.find(':') else {
        return Err(BookmarkError::InvalidUrl);
    };
    let scheme_raw = &trimmed[..colon];
    if scheme_raw.is_empty()
        || !scheme_raw.bytes().enumerate().all(|(idx, b)| {
            if idx == 0 {
                b.is_ascii_alphabetic()
            } else {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
            }
        })
    {
        return Err(BookmarkError::InvalidUrl);
    }

    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(BookmarkError::DisallowedScheme(scheme));
    }

    let after_colon = &trimmed[colon + 1..];
    let Some(rest) = after_colon.strip_prefix("//") else {
        return Err(BookmarkError::InvalidUrl);
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('\\') || authority.contains('@') {
        return Err(BookmarkError::InvalidUrl);
    }

    let host = parse_host_from_authority(authority)?;
    let url = format!("{scheme}://{rest}");
    Ok(ParsedBookmark { url, scheme, host })
}

/// Extracts the lowercased host from a validated `http://` / `https://` URL string.
pub fn bookmark_host_from_url(raw: &str) -> Option<String> {
    validate_http_url(raw).ok().map(|b| b.host)
}

fn parse_host_from_authority(authority: &str) -> Result<String, BookmarkError> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return Err(BookmarkError::InvalidUrl);
        };
        let ipv6 = &after_open[..close];
        if ipv6.is_empty()
            || !ipv6
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
            || !ipv6.contains(':')
        {
            return Err(BookmarkError::InvalidUrl);
        }
        let trailing = &after_open[close + 1..];
        if !trailing.is_empty() {
            let Some(port_str) = trailing.strip_prefix(':') else {
                return Err(BookmarkError::InvalidUrl);
            };
            validate_port(port_str)?;
        }
        return Ok(format!("[{}]", ipv6.to_ascii_lowercase()));
    }

    let (host_part, port_part) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port_str) = port_part {
        validate_port(port_str)?;
    }

    if host_part.is_empty()
        || host_part == "."
        || host_part == ".."
        || host_part.starts_with('.')
        || host_part.contains("..")
    {
        return Err(BookmarkError::InvalidUrl);
    }

    // Allow optional single trailing dot (FQDN), otherwise every dot-separated label must
    // consist solely of hostname label characters (ASCII alphanumeric, `-`, or non-ASCII
    // alphanumeric IDN characters) and must not start or end with `-`.
    let trimmed_fqdn = host_part.strip_suffix('.').unwrap_or(host_part);
    if trimmed_fqdn.is_empty() {
        return Err(BookmarkError::InvalidUrl);
    }
    let mut has_alnum = false;
    for label in trimmed_fqdn.split('.') {
        if label.is_empty() || label.starts_with('-') || label.ends_with('-') {
            return Err(BookmarkError::InvalidUrl);
        }
        for ch in label.chars() {
            if ch.is_ascii_alphanumeric() || (!ch.is_ascii() && ch.is_alphanumeric()) {
                has_alnum = true;
            } else if ch != '-' {
                return Err(BookmarkError::InvalidUrl);
            }
        }
    }
    if !has_alnum {
        return Err(BookmarkError::InvalidUrl);
    }

    Ok(host_part.to_ascii_lowercase())
}

fn validate_port(port_str: &str) -> Result<(), BookmarkError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BookmarkError::InvalidUrl);
    }
    let port: u16 = port_str.parse().map_err(|_| BookmarkError::InvalidUrl)?;
    if port == 0 {
        return Err(BookmarkError::InvalidUrl);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_crlf_and_lf_internet_shortcuts_with_comments() {
        let crlf = "\u{feff}; Bookmark comment\r\n# Another comment\r\n[InternetShortcut]\r\nURL=https://Example.COM/path?a=1&b=2#frag\r\nIconIndex=0\r\n";
        let parsed = parse_url_shortcut_str(crlf).expect("valid crlf shortcut");
        assert_eq!(parsed.scheme, "https");
        assert_eq!(parsed.host, "example.com");
        assert_eq!(parsed.url, "https://Example.COM/path?a=1&b=2#frag");

        let lf = "[DEFAULT]\nBASEURL=http://ignored.example/\n[internetshortcut]\n; comment\nurl = HTTP://docs.rs:8080/crate\n";
        let parsed = parse_url_shortcut_str(lf).expect("valid lf shortcut");
        assert_eq!(parsed.scheme, "http");
        assert_eq!(parsed.host, "docs.rs");
        assert_eq!(parsed.url, "http://docs.rs:8080/crate");
    }

    #[test]
    fn parses_ipv6_and_at_in_path_urls() {
        let ipv6 = "[InternetShortcut]\nURL=http://[::1]:8080/status\n";
        let parsed = parse_url_shortcut_str(ipv6).expect("valid ipv6 url");
        assert_eq!(parsed.host, "[::1]");

        let path_at = "[InternetShortcut]\nURL=https://mastodon.social/@artist/123\n";
        let parsed = parse_url_shortcut_str(path_at).expect("valid path @");
        assert_eq!(parsed.host, "mastodon.social");
    }

    #[test]
    fn rejects_missing_url_and_wrong_sections() {
        assert_eq!(
            parse_url_shortcut_str("[InternetShortcut]\nIconIndex=0\n"),
            Err(BookmarkError::MissingUrl)
        );
        assert_eq!(
            parse_url_shortcut_str("[InternetShortcut]\nURL=   \n"),
            Err(BookmarkError::MissingUrl)
        );
        assert_eq!(
            parse_url_shortcut_str("[OtherSection]\nURL=https://example.com\n"),
            Err(BookmarkError::MissingUrl)
        );
        assert_eq!(
            parse_url_shortcut_str("URL=https://example.com\n"),
            Err(BookmarkError::MissingUrl)
        );
    }

    #[test]
    fn rejects_disallowed_schemes_and_malformed_urls() {
        for (raw, expected_scheme) in [
            ("file:///etc/passwd", "file"),
            ("FILE://C:/Windows/System32/cmd.exe", "file"),
            ("javascript:alert(1)", "javascript"),
            ("JavaScript:void(0)", "javascript"),
            ("cmd:calc.exe", "cmd"),
            ("data:text/html,<script>alert(1)</script>", "data"),
            ("vbscript:msgbox(1)", "vbscript"),
            ("ftp://example.com/file.zip", "ftp"),
            ("smb://fileserver/share/doc.pdf", "smb"),
            ("ms-msdt:/id", "ms-msdt"),
        ] {
            let body = format!("[InternetShortcut]\r\nURL={raw}\r\n");
            assert_eq!(
                parse_url_shortcut_str(&body),
                Err(BookmarkError::DisallowedScheme(expected_scheme.to_string())),
                "must reject {raw}"
            );
        }

        for malformed in [
            "http://",
            "https:///no-host",
            "https://user:pass@example.com/",
            "https://example.com\\evil",
            r"\\server\share\file.exe",
            "https://example.com:99999/",
            "https://example.com:0/",
            "https://bad host.com/",
            "https://example.com/a\r\nb",
            "https://example.com/a\nb",
            "https://example.com/a\0b",
            "https://example.com/\u{009B}31m",
            "https://example.com/\u{0085}next",
            "https://ex%61mple.com/",
            "https://example$bad.com/",
            "https://example&bad.com/",
            "https://example(1).com/",
            "https://example+bad.com/",
            "https://example~bad.com/",
            "https://-bad.example.com/",
            "https://bad-.example.com/",
            "https://..",
            "not-a-url",
        ] {
            assert_eq!(
                validate_http_url(malformed),
                Err(BookmarkError::InvalidUrl),
                "must reject malformed {malformed}"
            );
        }
    }

    #[test]
    fn enforces_size_cap_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-bookmark-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let ok_path = dir.join("ok.url");
        std::fs::write(
            &ok_path,
            "[InternetShortcut]\r\nURL=https://rust-lang.org\r\n",
        )
        .unwrap();
        let parsed = parse_url_shortcut_file(&ok_path).expect("parse ok file");
        assert_eq!(parsed.host, "rust-lang.org");

        let big_path = dir.join("big.url");
        let mut big = String::from("[InternetShortcut]\r\nURL=https://example.com/");
        big.push_str(&"a".repeat(MAX_URL_FILE_BYTES as usize + 64));
        std::fs::write(&big_path, big).unwrap();
        assert_eq!(
            parse_url_shortcut_file(&big_path),
            Err(BookmarkError::TooLarge)
        );

        #[cfg(unix)]
        {
            let link_path = dir.join("link.url");
            std::os::unix::fs::symlink(&ok_path, &link_path).unwrap();
            assert_eq!(
                parse_url_shortcut_file(&link_path),
                Err(BookmarkError::Symlink)
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
