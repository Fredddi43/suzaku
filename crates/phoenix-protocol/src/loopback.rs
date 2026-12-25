//! Shared zero-dependency loopback HTTP/1.1 client and endpoint discovery for `phoenixd` and
//! `phoenix-desktop`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

/// Default port used by `phoenixd` when `server.json` is absent or omits a valid port.
pub const DEFAULT_DAEMON_PORT: u16 = 47120;
/// Default response size cap (4 MiB) for loopback JSON requests.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// File name holding daemon HTTP server configuration.
pub const SERVER_CONFIG_FILE: &str = "server.json";
/// File name holding the primary per-run daemon bearer token.
pub const RPC_TOKEN_FILE: &str = "rpc.token";
/// File name holding the paired mobile bearer token fallback.
pub const MOBILE_TOKEN_FILE: &str = "mobile.token";

/// Parsed HTTP response from a loopback request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackResponse {
    pub status: u16,
    pub status_line: String,
    pub body: Vec<u8>,
}

/// Errors produced by loopback endpoint communication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopbackError {
    /// Connecting to `127.0.0.1:<port>` failed.
    Unreachable(String),
    /// Socket I/O failure while sending the request or reading the response.
    Transport(String),
    /// The endpoint answered, but HTTP framing, headers, chunking, or size cap failed.
    InvalidResponse(String),
}

impl std::fmt::Display for LoopbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(msg) | Self::Transport(msg) | Self::InvalidResponse(msg) => {
                f.write_str(msg)
            }
        }
    }
}

/// Reads the daemon HTTP port from `server.json`, ignoring missing, malformed, or zero values.
pub fn read_daemon_port(data_dir: &Path) -> u16 {
    std::fs::read_to_string(data_dir.join(SERVER_CONFIG_FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("port").and_then(|p| p.as_u64()))
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_DAEMON_PORT)
}

/// Reads the primary per-run daemon token (`rpc.token`), returning `None` if absent or blank.
pub fn read_rpc_token(data_dir: &Path) -> Option<String> {
    read_non_empty_file(&data_dir.join(RPC_TOKEN_FILE))
}

/// Reads the daemon token from `rpc.token`, falling back to `mobile.token`.
pub fn read_daemon_token(data_dir: &Path) -> Option<String> {
    read_rpc_token(data_dir).or_else(|| read_non_empty_file(&data_dir.join(MOBILE_TOKEN_FILE)))
}

fn read_non_empty_file(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parameters for a single loopback HTTP/1.1 request.
#[derive(Debug, Clone, Copy)]
pub struct LoopbackRequest<'a> {
    pub port: u16,
    pub method: &'a str,
    pub path: &'a str,
    pub token: Option<&'a str>,
    pub body: Option<&'a [u8]>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub max_response_bytes: usize,
}

/// Connects to `127.0.0.1:<port>` with the given timeout.
///
/// Exposed so callers that must distinguish an unreachable daemon before validating local
/// credentials (such as `phoenixd --mcp-stdio`) can connect first and then call
/// [`send_request_on_stream`].
pub fn connect(port: u16, connect_timeout: Duration) -> Result<TcpStream, LoopbackError> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|err| LoopbackError::Unreachable(err.to_string()))
}

/// Sends a loopback HTTP/1.1 request with `Connection: close`, exact status parsing, chunked
/// decoding, and a hard byte cap on the raw response.
pub fn send_request(req: LoopbackRequest<'_>) -> Result<LoopbackResponse, LoopbackError> {
    let stream = connect(req.port, req.connect_timeout)?;
    send_request_on_stream(stream, req)
}

/// Sends a loopback HTTP/1.1 request on an already-connected loopback `TcpStream`.
pub fn send_request_on_stream(
    mut stream: TcpStream,
    req: LoopbackRequest<'_>,
) -> Result<LoopbackResponse, LoopbackError> {
    let _ = stream.set_read_timeout(Some(req.read_timeout));
    let _ = stream.set_write_timeout(Some(req.write_timeout));

    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n",
        req.method, req.path, req.port
    );
    if let Some(tok) = req.token {
        head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some(payload) = req.body {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    head.push_str("\r\n");

    let mut wire = head.into_bytes();
    if let Some(payload) = req.body {
        wire.extend_from_slice(payload);
    }

    stream
        .write_all(&wire)
        .and_then(|()| stream.flush())
        .map_err(|err| LoopbackError::Transport(format!("failed to send request: {err}")))?;

    let mut raw = Vec::new();
    let cap = req.max_response_bytes.saturating_add(1);
    stream
        .take(cap as u64)
        .read_to_end(&mut raw)
        .map_err(|err| LoopbackError::Transport(format!("failed to read response: {err}")))?;
    if raw.len() > req.max_response_bytes {
        return Err(LoopbackError::InvalidResponse(format!(
            "response exceeded {} bytes",
            req.max_response_bytes
        )));
    }
    parse_http_response(&raw)
}

/// Parses a raw HTTP/1.x response buffer into status code, status line, and decoded body.
pub fn parse_http_response(raw: &[u8]) -> Result<LoopbackResponse, LoopbackError> {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(LoopbackError::InvalidResponse(
            "malformed HTTP response".to_string(),
        ));
    };
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|_| LoopbackError::InvalidResponse("non-UTF-8 HTTP headers".to_string()))?;
    let status_line = head.lines().next().unwrap_or("").to_string();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            LoopbackError::InvalidResponse(format!("invalid HTTP status line `{status_line}`"))
        })?;
    let body_bytes = &raw[split + 4..];
    let is_chunked = head.lines().skip(1).any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
    });
    let body = if is_chunked {
        decode_chunked_body(body_bytes).ok_or_else(|| {
            LoopbackError::InvalidResponse("invalid chunked HTTP body".to_string())
        })?
    } else {
        body_bytes.to_vec()
    };
    Ok(LoopbackResponse {
        status,
        status_line,
        body,
    })
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body.
pub fn decode_chunked_body(mut input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = input.windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&input[..crlf]).ok()?.trim();
        let size_hex = size_str.split(';').next().unwrap_or(size_str).trim();
        let size = usize::from_str_radix(size_hex, 16).ok()?;
        input = &input[crlf + 2..];
        if size == 0 {
            break;
        }
        if input.len() < size.checked_add(2)? || &input[size..size + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("phx-loopback-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn decode_chunked_handles_extensions_and_multi_chunk() {
        let raw = b"5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(
            decode_chunked_body(raw).as_deref(),
            Some(b"hello world".as_slice())
        );
    }

    #[test]
    fn decode_chunked_rejects_truncated_and_malformed_chunks() {
        assert_eq!(decode_chunked_body(b"5\r\nhel"), None);
        assert_eq!(decode_chunked_body(b"5\r\nhelloXX0\r\n\r\n"), None);
        assert_eq!(decode_chunked_body(b"zz\r\nhello\r\n0\r\n\r\n"), None);
    }

    #[test]
    fn parse_response_decodes_status_and_chunked_body() {
        let raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, Chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        let resp = parse_http_response(raw).expect("valid response");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.status_line, "HTTP/1.1 200 OK");
        assert_eq!(resp.body, b"{}");
    }

    #[test]
    fn parse_response_accepts_202_without_trailing_space() {
        let raw = b"HTTP/1.1 202\r\nContent-Length: 0\r\n\r\n";
        let resp = parse_http_response(raw).expect("valid response");
        assert_eq!(resp.status, 202);
        assert!(resp.body.is_empty());
    }

    #[test]
    fn parse_response_rejects_malformed_inputs() {
        assert!(matches!(
            parse_http_response(b"HTTP/1.1 200 OK"),
            Err(LoopbackError::InvalidResponse(_))
        ));
        assert!(matches!(
            parse_http_response(b"HTTP/1.1 nope\r\n\r\n"),
            Err(LoopbackError::InvalidResponse(_))
        ));
        assert!(matches!(
            parse_http_response(b"HTTP/1.1 200 \xff\r\n\r\n"),
            Err(LoopbackError::InvalidResponse(_))
        ));
        assert!(matches!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhi"),
            Err(LoopbackError::InvalidResponse(_))
        ));
    }

    #[test]
    fn read_daemon_port_filters_missing_invalid_and_zero() {
        let dir = unique_temp_dir("port");
        assert_eq!(read_daemon_port(&dir), DEFAULT_DAEMON_PORT);

        std::fs::write(dir.join(SERVER_CONFIG_FILE), "not json").unwrap();
        assert_eq!(read_daemon_port(&dir), DEFAULT_DAEMON_PORT);

        std::fs::write(dir.join(SERVER_CONFIG_FILE), r#"{"port":0}"#).unwrap();
        assert_eq!(read_daemon_port(&dir), DEFAULT_DAEMON_PORT);

        std::fs::write(dir.join(SERVER_CONFIG_FILE), r#"{"port":48123}"#).unwrap();
        assert_eq!(read_daemon_port(&dir), 48123);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_tokens_prefer_rpc_and_ignore_blank_files() {
        let dir = unique_temp_dir("tokens");
        assert_eq!(read_rpc_token(&dir), None);
        assert_eq!(read_daemon_token(&dir), None);

        std::fs::write(dir.join(RPC_TOKEN_FILE), "  \n").unwrap();
        std::fs::write(dir.join(MOBILE_TOKEN_FILE), " mobile-tok \n").unwrap();
        assert_eq!(read_rpc_token(&dir), None);
        assert_eq!(read_daemon_token(&dir).as_deref(), Some("mobile-tok"));

        std::fs::write(dir.join(RPC_TOKEN_FILE), " rpc-tok \n").unwrap();
        assert_eq!(read_rpc_token(&dir).as_deref(), Some("rpc-tok"));
        assert_eq!(read_daemon_token(&dir).as_deref(), Some("rpc-tok"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_request_round_trips_headers_body_and_chunked_response() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut received = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = sock.read(&mut buf).expect("read request");
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
                if let Some(split) = received.windows(4).position(|w| w == b"\r\n\r\n")
                    && received.len() >= split + 4 + 13
                {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&received).into_owned();
            let reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\n{\"ok\": 1}\r\n0\r\n\r\n";
            sock.write_all(reply).expect("write reply");
            let _ = sock.flush();
            let _ = sock.shutdown(std::net::Shutdown::Write);
            req
        });

        let resp = send_request(LoopbackRequest {
            port,
            method: "POST",
            path: "/mcp",
            token: Some("secret-token"),
            body: Some(br#"{"ping":true}"#),
            connect_timeout: Duration::from_secs(1),
            read_timeout: Duration::from_secs(2),
            write_timeout: Duration::from_secs(2),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        })
        .expect("send_request");

        let raw_req = server.join().expect("server thread");
        assert!(raw_req.starts_with("POST /mcp HTTP/1.1\r\n"));
        assert!(raw_req.contains("Authorization: Bearer secret-token\r\n"));
        assert!(raw_req.contains("Content-Type: application/json\r\n"));
        assert!(raw_req.contains("Content-Length: 13\r\n"));
        assert!(raw_req.ends_with("\r\n\r\n{\"ping\":true}"));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, br#"{"ok": 1}"#);
    }

    #[test]
    fn send_request_enforces_response_size_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut received = Vec::new();
            let mut buf = [0u8; 512];
            while !received.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).expect("read request");
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
            }
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n0123456789abcdef");
            let _ = sock.flush();
            let _ = sock.shutdown(std::net::Shutdown::Write);
        });

        let err = send_request(LoopbackRequest {
            port,
            method: "GET",
            path: "/big",
            token: None,
            body: None,
            connect_timeout: Duration::from_secs(1),
            read_timeout: Duration::from_secs(2),
            write_timeout: Duration::from_secs(2),
            max_response_bytes: 16,
        })
        .expect_err("should fail cap");

        let _ = server.join();
        assert!(matches!(
            err,
            LoopbackError::InvalidResponse(msg) if msg.contains("exceeded 16 bytes")
        ));
    }

    #[test]
    fn send_request_reports_unreachable_when_no_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let err = send_request(LoopbackRequest {
            port,
            method: "GET",
            path: "/",
            token: None,
            body: None,
            connect_timeout: Duration::from_millis(250),
            read_timeout: Duration::from_secs(1),
            write_timeout: Duration::from_secs(1),
            max_response_bytes: 1024,
        })
        .expect_err("closed port");
        assert!(matches!(err, LoopbackError::Unreachable(_)));
    }
}
