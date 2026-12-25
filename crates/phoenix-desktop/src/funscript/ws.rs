//! A minimal WebSocket client (RFC 6455, `ws://` only) for talking to a local Intiface server.
//!
//! Just what the Buttplug protocol needs: the client handshake, masked text frames out, text /
//! ping / close frames in (with pong replies and message reassembly), and read timeouts so one
//! worker thread can interleave reads with its own timing. The server's `Sec-WebSocket-Accept`
//! is not verified: the peer is a program on this machine the user pointed Suzaku at, and
//! nothing from a web page can reach this code.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use base64::Engine as _;

/// Largest message accepted (a device list is a few KB).
pub const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    Text(String),
    Closed,
}

#[derive(Debug)]
pub enum WsError {
    /// Could not connect or the handshake was refused.
    Connect(String),
    /// The connection broke or the peer sent something invalid.
    Broken(String),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(m) | Self::Broken(m) => f.write_str(m),
        }
    }
}

pub struct WsClient {
    stream: TcpStream,
    inbox: Vec<u8>,
    /// Text fragments of a message that continues in later frames.
    partial: Option<Vec<u8>>,
}

/// Splits `ws://host:port/path` into its parts.
pub fn parse_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .trim()
        .strip_prefix("ws://")
        .ok_or_else(|| "The address must start with ws:// (Intiface Central's default is ws://127.0.0.1:12345).".to_string())?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| "The port in the address is not a number.".to_string())?,
        ),
        None => (authority, 80),
    };
    if host.is_empty() {
        return Err("The address has no host.".to_string());
    }
    Ok((host.to_string(), port, path))
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    if getrandom::getrandom(&mut out).is_err() {
        // Masking needs no secrecy; fall back to the clock rather than failing the connection.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.subsec_nanos());
        for (i, b) in out.iter_mut().enumerate() {
            *b = (t >> (i % 4 * 8)) as u8 ^ (i as u8).wrapping_mul(31);
        }
    }
    out
}

impl WsClient {
    pub fn connect(url: &str) -> Result<Self, WsError> {
        let (host, port, path) = parse_url(url).map_err(WsError::Connect)?;
        let addr = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|_| WsError::Connect(format!("Could not find {host}.")))?
            .next()
            .ok_or_else(|| WsError::Connect(format!("Could not find {host}.")))?;
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| {
            WsError::Connect(match e.kind() {
                std::io::ErrorKind::ConnectionRefused => {
                    format!("Nothing is listening at {host}:{port}. Start the server in Intiface Central.")
                }
                std::io::ErrorKind::TimedOut => format!("{host}:{port} did not answer."),
                _ => format!("Could not connect to {host}:{port}."),
            })
        })?;
        let _ = stream.set_nodelay(true);
        let key = base64::engine::general_purpose::STANDARD.encode(random_bytes::<16>());
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).map_err(|_| {
            WsError::Connect("The connection closed during the handshake.".to_string())
        })?;
        stream
            .set_read_timeout(Some(CONNECT_TIMEOUT))
            .map_err(|_| WsError::Connect("Could not set up the connection.".to_string()))?;
        // Read the response head byte-wise so frames sent right after it stay in the stream.
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => {
                    return Err(WsError::Connect(
                        "The server did not answer the handshake.".to_string(),
                    ));
                }
            }
            if head.len() > 16 * 1024 {
                return Err(WsError::Connect(
                    "The server's handshake reply was too long.".to_string(),
                ));
            }
        }
        let status = String::from_utf8_lossy(&head);
        if !status.starts_with("HTTP/1.1 101") {
            return Err(WsError::Connect(
                "The server did not accept a WebSocket connection. Is this Intiface's address?"
                    .to_string(),
            ));
        }
        Ok(Self {
            stream,
            inbox: Vec::new(),
            partial: None,
        })
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsError> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= 0xFFFF {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = random_bytes::<4>();
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stream
            .write_all(&frame)
            .map_err(|_| WsError::Broken("The connection to the server was lost.".to_string()))
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), WsError> {
        self.write_frame(1, text.as_bytes())
    }

    /// Sends a close frame (best effort) and drops the connection.
    pub fn close(mut self) {
        let _ = self.write_frame(8, &[0x03, 0xE8]);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// Waits up to `timeout` for the next message. `Ok(None)` is a timeout with nothing complete.
    pub fn recv(&mut self, timeout: Duration) -> Result<Option<Message>, WsError> {
        loop {
            if let Some(message) = self.take_frame()? {
                return Ok(Some(message));
            }
            let _ = self
                .stream
                .set_read_timeout(Some(timeout.max(Duration::from_millis(1))));
            let mut buf = [0u8; 8192];
            match self.stream.read(&mut buf) {
                Ok(0) => return Ok(Some(Message::Closed)),
                Ok(n) => self.inbox.extend_from_slice(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(_) => {
                    return Err(WsError::Broken(
                        "The connection to the server was lost.".to_string(),
                    ));
                }
            }
        }
    }

    /// Decodes one complete frame from the inbox, if there is one; returns a message when the
    /// frame completes a text message or closes the connection.
    fn take_frame(&mut self) -> Result<Option<Message>, WsError> {
        loop {
            let Some(Frame {
                fin,
                opcode,
                payload,
                used,
            }) = decode_frame(&self.inbox)?
            else {
                return Ok(None);
            };
            self.inbox.drain(..used);
            match opcode {
                0..=2 => {
                    let buf = self.partial.get_or_insert_with(Vec::new);
                    if buf.len() + payload.len() > MAX_MESSAGE_BYTES {
                        return Err(WsError::Broken(
                            "The server sent a message that is too large.".to_string(),
                        ));
                    }
                    buf.extend_from_slice(&payload);
                    if fin {
                        let bytes = self.partial.take().unwrap_or_default();
                        if opcode != 2 {
                            return Ok(Some(Message::Text(
                                String::from_utf8_lossy(&bytes).into_owned(),
                            )));
                        }
                    }
                }
                8 => return Ok(Some(Message::Closed)),
                9 => self.write_frame(10, &payload)?,
                _ => {}
            }
        }
    }
}

/// One decoded frame and how many input bytes it used.
struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
    used: usize,
}

/// The first complete frame in `buf`, if there is one.
fn decode_frame(buf: &[u8]) -> Result<Option<Frame>, WsError> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    let opcode = buf[0] & 0x0F;
    let masked = buf[1] & 0x80 != 0;
    let mut len = u64::from(buf[1] & 0x7F);
    let mut pos = 2;
    if len == 126 {
        if buf.len() < 4 {
            return Ok(None);
        }
        len = u64::from(u16::from_be_bytes([buf[2], buf[3]]));
        pos = 4;
    } else if len == 127 {
        if buf.len() < 10 {
            return Ok(None);
        }
        len = u64::from_be_bytes(buf[2..10].try_into().unwrap_or([0; 8]));
        pos = 10;
    }
    if len as usize > MAX_MESSAGE_BYTES {
        return Err(WsError::Broken(
            "The server sent a message that is too large.".to_string(),
        ));
    }
    let mask = if masked {
        if buf.len() < pos + 4 {
            return Ok(None);
        }
        let m = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
        pos += 4;
        Some(m)
    } else {
        None
    };
    let end = pos + len as usize;
    if buf.len() < end {
        return Ok(None);
    }
    let mut payload = buf[pos..end].to_vec();
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok(Some(Frame {
        fin,
        opcode,
        payload,
        used: end,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Server-side frame (unmasked).
    pub(crate) fn server_frame(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![if fin { 0x80 } else { 0 } | opcode];
        if payload.len() < 126 {
            f.push(payload.len() as u8);
        } else {
            f.push(126);
            f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        f.extend_from_slice(payload);
        f
    }

    /// Reads one masked client frame; returns `(opcode, payload)`.
    pub(crate) fn read_client_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).unwrap();
        assert!(head[1] & 0x80 != 0, "client frames must be masked");
        let mut len = u64::from(head[1] & 0x7F);
        if len == 126 {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).unwrap();
            len = u64::from(u16::from_be_bytes(b));
        }
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; len as usize];
        stream.read_exact(&mut payload).unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        (head[0] & 0x0F, payload)
    }

    /// Accepts one connection, answers the handshake and returns the stream and request head.
    pub(crate) fn accept(listener: &TcpListener) -> (TcpStream, String) {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: x\r\n\r\n")
            .unwrap();
        (stream, String::from_utf8(head).unwrap())
    }

    #[test]
    fn urls_split_into_host_port_and_path() {
        assert_eq!(
            parse_url("ws://127.0.0.1:12345").unwrap(),
            ("127.0.0.1".into(), 12345, "/".into())
        );
        assert_eq!(
            parse_url(" ws://localhost/buttplug ").unwrap(),
            ("localhost".into(), 80, "/buttplug".into())
        );
        assert!(parse_url("http://x").unwrap_err().contains("ws://"));
        assert!(parse_url("ws://:1").is_err());
        assert!(parse_url("ws://h:notaport").is_err());
    }

    #[test]
    fn handshake_send_receive_ping_fragments_and_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, head) = accept(&listener);
            assert!(head.starts_with("GET / HTTP/1.1\r\n"));
            assert!(
                head.contains("Upgrade: websocket") && head.contains("Sec-WebSocket-Version: 13")
            );
            let (op, payload) = read_client_frame(&mut stream);
            assert_eq!((op, payload.as_slice()), (1, b"hello".as_slice()));
            // A ping (must be answered), then a message split over two frames, then a close.
            stream.write_all(&server_frame(9, true, b"p")).unwrap();
            let (op, payload) = read_client_frame(&mut stream);
            assert_eq!(
                (op, payload.as_slice()),
                (10, b"p".as_slice()),
                "pong echoes the ping"
            );
            stream.write_all(&server_frame(1, false, b"he")).unwrap();
            stream.write_all(&server_frame(0, true, b"llo")).unwrap();
            let big = vec![b'x'; 300];
            stream.write_all(&server_frame(1, true, &big)).unwrap();
            stream
                .write_all(&server_frame(8, true, &[0x03, 0xE8]))
                .unwrap();
        });
        let mut ws = WsClient::connect(&format!("ws://127.0.0.1:{port}")).unwrap();
        ws.send_text("hello").unwrap();
        let t = Duration::from_secs(2);
        assert_eq!(ws.recv(t).unwrap(), Some(Message::Text("hello".into())));
        assert_eq!(ws.recv(t).unwrap(), Some(Message::Text("x".repeat(300))));
        assert_eq!(ws.recv(t).unwrap(), Some(Message::Closed));
        server.join().unwrap();
    }

    #[test]
    fn recv_times_out_quietly_and_a_refused_connection_names_the_cause() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (_stream, _) = accept(&listener);
            std::thread::sleep(Duration::from_millis(300));
        });
        let mut ws = WsClient::connect(&format!("ws://127.0.0.1:{port}")).unwrap();
        assert_eq!(ws.recv(Duration::from_millis(30)).unwrap(), None);
        server.join().unwrap();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let err = WsClient::connect(&format!("ws://127.0.0.1:{port}"))
            .err()
            .unwrap()
            .to_string();
        // macOS drops a SYN to a bound but non-listening port instead of refusing it, so there
        // the reserved port reads as a timeout.
        assert!(
            err.contains("Nothing is listening")
                || err.contains("Could not connect")
                || (cfg!(target_os = "macos") && err.contains("did not answer")),
            "{err}"
        );
    }

    #[test]
    fn a_server_that_is_not_a_websocket_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let err = WsClient::connect(&format!("ws://127.0.0.1:{port}"))
            .err()
            .unwrap();
        assert!(err.to_string().contains("WebSocket"), "{err}");
        server.join().unwrap();
    }
}
