//! Local IPC transport for zero-overhead desktop RPC: length-prefixed `postcard`
//! [`RpcEnvelope`] messages over a Unix domain socket (loopback TCP where Unix sockets are
//! unavailable).
//!
//! Wire format: a 4-byte big-endian payload length followed by the `postcard`-encoded envelope.
//! Frames larger than [`MAX_IPC_FRAME_BYTES`] are rejected before allocating, and every request
//! is executed on the blocking pool so the SQLite writer mutex never stalls the async executor.

use std::path::{Path, PathBuf};
use std::time::Duration;

use phoenix_core::{PhoenixError, Result};
use phoenix_protocol::{RpcEnvelope, RpcRequest, RpcResponse};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::state::DaemonState;

/// Largest accepted IPC frame (16 MiB), matching the HTTP body limit.
pub const MAX_IPC_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// Default bound on one full request/response exchange, including connect.
///
/// A daemon that blocks on a stuck SQLite writer or a peer that accepts the socket but never
/// answers must not pin the desktop UI forever.
pub const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Where and how to expose the local IPC endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcServerConfig {
    /// Unix socket path on Unix; on platforms without Unix sockets, the discovery file that
    /// receives the loopback `host:port` the daemon bound.
    pub socket_path: PathBuf,
}

impl IpcServerConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }
}

/// Serves IPC backed by an ephemeral in-memory daemon (no library contents).
///
/// Callers that own a real [`DaemonState`] should use [`serve_ipc_with_state`] instead; this
/// variant exists so small tools and smoke tests can start a socket without a database path.
pub async fn serve_ipc(cfg: IpcServerConfig) -> Result<()> {
    let state = DaemonState::open_in_memory()?;
    serve_ipc_with_state(cfg, state).await
}

/// Binds `cfg.socket_path` and serves RPC requests against `state` until the listener fails.
///
/// A stale socket file left by a previous run is removed first; an existing non-socket file is
/// reported instead of being deleted.
#[cfg(unix)]
pub async fn serve_ipc_with_state(cfg: IpcServerConfig, state: DaemonState) -> Result<()> {
    let path = cfg.socket_path;
    prepare_socket_path(&path)?;

    let listener = tokio::net::UnixListener::bind(&path)?;
    // The socket is local-only; keep it private to the owning user.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    tracing::info!(socket = %path.display(), "local IPC listening");

    loop {
        let (stream, _addr) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, state).await {
                tracing::warn!(%error, "ipc connection closed with error");
            }
        });
    }
}

/// Loopback TCP fallback for platforms without Unix domain sockets in this build.
///
/// Binds an ephemeral `127.0.0.1` port and writes the resulting `host:port` into
/// `cfg.socket_path`, so clients discover the endpoint the same way they find a socket path.
#[cfg(not(unix))]
pub async fn serve_ipc_with_state(cfg: IpcServerConfig, state: DaemonState) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    if let Some(parent) = cfg.socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&cfg.socket_path, addr.to_string()).await?;
    tracing::info!(%addr, endpoint = %cfg.socket_path.display(), "local IPC listening on loopback TCP");

    loop {
        let (stream, _addr) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, state).await {
                tracing::warn!(%error, "ipc connection closed with error");
            }
        });
    }
}

/// Sends one request to a running daemon and waits for the correlated response.
#[cfg(unix)]
pub async fn send_ipc_request(
    socket_path: &Path,
    envelope: &RpcEnvelope<RpcRequest>,
) -> Result<RpcEnvelope<RpcResponse>> {
    let connect = tokio::net::UnixStream::connect(socket_path);
    let stream = tokio::time::timeout(DEFAULT_IPC_TIMEOUT, connect)
        .await
        .map_err(|_| PhoenixError::Protocol("IPC request timed out".into()))??;
    exchange(stream, envelope).await
}

/// Loopback TCP fallback: reads the endpoint written by [`serve_ipc_with_state`].
#[cfg(not(unix))]
pub async fn send_ipc_request(
    socket_path: &Path,
    envelope: &RpcEnvelope<RpcRequest>,
) -> Result<RpcEnvelope<RpcResponse>> {
    let endpoint = tokio::fs::read_to_string(socket_path).await?;
    let addr: std::net::SocketAddr = endpoint.trim().parse().map_err(|error| {
        PhoenixError::Protocol(format!(
            "invalid ipc endpoint {:?} in {}: {error}",
            endpoint.trim(),
            socket_path.display()
        ))
    })?;
    let connect = tokio::net::TcpStream::connect(addr);
    let stream = tokio::time::timeout(DEFAULT_IPC_TIMEOUT, connect)
        .await
        .map_err(|_| PhoenixError::Protocol("IPC request timed out".into()))??;
    exchange(stream, envelope).await
}

/// Serves sequential request/response pairs for one client connection until it closes.
async fn serve_connection<S>(stream: S, state: DaemonState) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    while let Some(frame) = read_frame(&mut reader).await? {
        let envelope: RpcEnvelope<RpcRequest> = postcard::from_bytes(&frame)
            .map_err(|error| PhoenixError::Protocol(format!("malformed ipc request: {error}")))?;
        let RpcEnvelope {
            request_id,
            payload,
        } = envelope;
        let state = state.clone();
        let response = tokio::task::spawn_blocking(move || state.handle_rpc(payload))
            .await
            .map_err(|error| PhoenixError::Storage(format!("ipc worker failed: {error}")))?;
        write_frame(
            &mut writer,
            &RpcEnvelope {
                request_id,
                payload: response,
            },
        )
        .await?;
    }
    Ok(())
}

/// Writes one request and reads exactly one response over any duplex stream.
async fn exchange<S>(
    stream: S,
    envelope: &RpcEnvelope<RpcRequest>,
) -> Result<RpcEnvelope<RpcResponse>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    exchange_with_timeout(stream, envelope, DEFAULT_IPC_TIMEOUT).await
}

/// [`exchange`] with an explicit bound on the write/flush/read portion of the exchange.
pub async fn exchange_with_timeout<S>(
    stream: S,
    envelope: &RpcEnvelope<RpcRequest>,
    timeout: Duration,
) -> Result<RpcEnvelope<RpcResponse>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    tokio::time::timeout(timeout, write_frame(&mut writer, envelope))
        .await
        .map_err(|_| PhoenixError::Protocol("IPC request timed out".into()))??;
    let frame = tokio::time::timeout(timeout, read_frame(&mut reader))
        .await
        .map_err(|_| PhoenixError::Protocol("IPC request timed out".into()))??
        .ok_or_else(|| {
            PhoenixError::Protocol("ipc peer closed before sending a response".into())
        })?;
    postcard::from_bytes(&frame)
        .map_err(|error| PhoenixError::Protocol(format!("malformed ipc response: {error}")))
}

/// Reads one length-prefixed frame, returning `None` on a clean end of stream.
///
/// A stream that ends after a partial length prefix is a truncated frame, not a clean close:
/// it is reported as an error so callers do not treat a broken connection as "no request".
async fn read_frame<R>(reader: &mut R) -> Result<Option<Vec<u8>>>
where
    R: AsyncRead + Unpin,
{
    let mut length = [0u8; 4];
    let mut filled = 0;
    while filled < length.len() {
        match reader.read(&mut length[filled..]).await {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(PhoenixError::Protocol("truncated IPC frame header".into()));
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let length = u32::from_be_bytes(length);
    if length > MAX_IPC_FRAME_BYTES {
        return Err(PhoenixError::Protocol(format!(
            "ipc frame of {length} bytes exceeds the {MAX_IPC_FRAME_BYTES}-byte limit"
        )));
    }
    let mut frame = vec![0u8; length as usize];
    reader.read_exact(&mut frame).await?;
    Ok(Some(frame))
}

/// Writes one length-prefixed frame, refusing to emit oversized payloads.
async fn write_frame<W, T>(writer: &mut W, envelope: &RpcEnvelope<T>) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = postcard::to_allocvec(envelope)
        .map_err(|error| PhoenixError::Protocol(format!("failed to encode ipc frame: {error}")))?;
    let length = u32::try_from(payload.len())
        .map_err(|_| PhoenixError::Protocol("ipc frame exceeds the u32 length field".into()))?;
    if length > MAX_IPC_FRAME_BYTES {
        return Err(PhoenixError::Protocol(format!(
            "ipc frame of {length} bytes exceeds the {MAX_IPC_FRAME_BYTES}-byte limit"
        )));
    }
    writer.write_all(&length.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Creates the (private) socket directory and removes a stale socket left by a previous
/// daemon run, while refusing to steal a socket a live daemon is still listening on.
#[cfg(unix)]
fn prepare_socket_path(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt};

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        // The socket and its directory are private to the owning user; 0700 keeps other local
        // accounts from reaching the RPC surface through the socket.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            // A bound socket that still accepts connections belongs to a live daemon: never
            // unlink it, or a second instance would silently hijack the desktop's endpoint.
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => Err(already_listening(path)),
                Err(error) if is_live_socket_error(&error) => Err(already_listening(path)),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    std::fs::remove_file(path)?;
                    Ok(())
                }
                Err(error) => Err(error.into()),
            }
        }
        Ok(_) => Err(PhoenixError::InvalidInput(format!(
            "ipc socket path {} exists and is not a socket",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn already_listening(path: &Path) -> PhoenixError {
    PhoenixError::InvalidInput(format!(
        "another suzakud instance is already listening on {}",
        path.display()
    ))
}

/// `connect` on a live but momentarily busy listener can report "in progress" instead of
/// `Ok`, which still proves a daemon owns the socket. (`ErrorKind::InProgress` is unstable,
/// so the raw errno is compared instead.)
#[cfg(unix)]
fn is_live_socket_error(error: &std::io::Error) -> bool {
    #[cfg(target_os = "linux")]
    const EINPROGRESS: i32 = 115;
    #[cfg(not(target_os = "linux"))]
    const EINPROGRESS: i32 = 36;

    error.kind() == std::io::ErrorKind::WouldBlock || error.raw_os_error() == Some(EINPROGRESS)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;

    async fn spawn_server() -> (TempDir, PathBuf, DaemonState) {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("phoenix.sock");
        let state = DaemonState::open_in_memory().expect("state");
        let server = serve_ipc_with_state(
            IpcServerConfig {
                socket_path: socket_path.clone(),
            },
            state.clone(),
        );
        tokio::spawn(server);

        for _ in 0..200 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(socket_path.exists(), "ipc socket was never created");
        (dir, socket_path, state)
    }

    #[tokio::test]
    async fn ipc_round_trips_ping_and_stats() {
        let (_dir, socket_path, state) = spawn_server().await;

        let pong = send_ipc_request(
            &socket_path,
            &RpcEnvelope {
                request_id: 42,
                payload: RpcRequest::Ping,
            },
        )
        .await
        .expect("ping over ipc");
        assert_eq!(pong.request_id, 42);
        assert!(matches!(pong.payload, RpcResponse::Pong { .. }));

        let stats = send_ipc_request(
            &socket_path,
            &RpcEnvelope {
                request_id: 43,
                payload: RpcRequest::GetStats,
            },
        )
        .await
        .expect("stats over ipc");
        assert_eq!(stats.request_id, 43);
        match stats.payload {
            RpcResponse::Stats(stats) => {
                assert_eq!(stats.total_items, 0);
                assert_eq!(stats.epoch, state.current_epoch());
            }
            other => panic!("expected Stats, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn every_rpc_variant_travels_over_ipc() {
        use phoenix_core::{ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId, Query};
        use phoenix_protocol::{QueryHandle, ThumbRequest, ThumbTier, WindowRequest};

        let (_dir, socket_path, _state) = spawn_server().await;
        let variants = vec![
            RpcRequest::Ping,
            RpcRequest::GetStats,
            RpcRequest::OpenQuery {
                query: Query::default(),
            },
            RpcRequest::CloseQuery {
                handle: QueryHandle(999),
            },
            RpcRequest::FetchWindow(WindowRequest {
                handle: QueryHandle(999),
                offset: 0,
                limit: 8,
            }),
            RpcRequest::FetchThumbs(ThumbRequest {
                tier: ThumbTier::T0ThumbHash,
                item_ids: vec![ItemId(1)],
            }),
            RpcRequest::GetItem { id: ItemId(999) },
            RpcRequest::ListFolders,
            RpcRequest::GetFolder { id: FolderId(999) },
            RpcRequest::ListTags,
            RpcRequest::ListTagGroups,
            RpcRequest::ApplyChangeSet {
                change_set: ChangeSet {
                    id: ChangeSetId(999),
                    summary: "transport coverage".into(),
                    actor: "test".into(),
                    created_at_ms: 0,
                    state: ChangeSetState::Proposed,
                    ops: Vec::new(),
                },
            },
            RpcRequest::UndoChangeSet {
                id: ChangeSetId(999),
            },
        ];

        for (index, payload) in variants.into_iter().enumerate() {
            let request_id = 2_000 + index as u64;
            let response = send_ipc_request(
                &socket_path,
                &RpcEnvelope {
                    request_id,
                    payload: payload.clone(),
                },
            )
            .await
            .expect("ipc request");
            assert_eq!(
                response.request_id, request_id,
                "request_id lost for {payload:?}"
            );
        }
    }

    #[tokio::test]
    async fn ipc_rejects_oversized_frames_without_closing_the_listener() {
        let (_dir, socket_path, _state) = spawn_server().await;

        let mut stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect");
        let oversized = MAX_IPC_FRAME_BYTES + 1;
        stream
            .write_all(&oversized.to_be_bytes())
            .await
            .expect("write length header");

        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
            .await
            .expect("server should close the connection promptly")
            .expect("read result");
        assert_eq!(read, 0, "oversized frame must be dropped, not answered");

        // The listener itself stays healthy for subsequent clients.
        let pong = send_ipc_request(
            &socket_path,
            &RpcEnvelope {
                request_id: 7,
                payload: RpcRequest::Ping,
            },
        )
        .await
        .expect("ping after rejection");
        assert_eq!(pong.request_id, 7);
    }

    #[tokio::test]
    async fn ipc_server_replaces_a_stale_socket_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("phoenix.sock");

        // Leave a real (but dead) socket behind, as a crashed daemon would.
        let stale = tokio::net::UnixListener::bind(&socket_path).expect("bind stale socket");
        drop(stale);

        let state = DaemonState::open_in_memory().expect("state");
        let server = serve_ipc_with_state(
            IpcServerConfig {
                socket_path: socket_path.clone(),
            },
            state,
        );
        tokio::spawn(server);
        for _ in 0..200 {
            if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("server never bound over the stale socket");
    }

    #[tokio::test]
    async fn ipc_server_refuses_to_steal_a_live_socket() {
        let (_dir, socket_path, _state) = spawn_server().await;

        let second = serve_ipc_with_state(
            IpcServerConfig::new(socket_path.clone()),
            DaemonState::open_in_memory().expect("second state"),
        )
        .await;
        match second {
            Err(PhoenixError::InvalidInput(message)) => {
                assert!(
                    message.contains("already listening"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected InvalidInput for a live socket, got {other:?}"),
        }

        // The original daemon still owns the endpoint and answers requests.
        let pong = send_ipc_request(
            &socket_path,
            &RpcEnvelope {
                request_id: 31,
                payload: RpcRequest::Ping,
            },
        )
        .await
        .expect("live daemon still answers");
        assert_eq!(pong.request_id, 31);
    }

    #[tokio::test]
    async fn exchange_with_timeout_fails_against_a_silent_peer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("silent.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind silent listener");
        let server = tokio::spawn(async move {
            // Accept the connection and never answer.
            let (stream, _) = listener.accept().await.expect("accept");
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            drop(stream);
        });

        let stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect to silent peer");
        let started = std::time::Instant::now();
        let result = exchange_with_timeout(
            stream,
            &RpcEnvelope {
                request_id: 5,
                payload: RpcRequest::Ping,
            },
            std::time::Duration::from_millis(50),
        )
        .await;
        match result {
            Err(PhoenixError::Protocol(message)) => {
                assert!(message.contains("timed out"), "unexpected error: {message}");
            }
            other => panic!("expected a timeout protocol error, got {other:?}"),
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "timeout did not fire promptly"
        );
        server.abort();
    }

    #[tokio::test]
    async fn truncated_frame_header_is_an_error_not_a_clean_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("truncated.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind listener");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            // Two of four length bytes, then a hard close.
            stream
                .write_all(&[0, 0])
                .await
                .expect("write partial header");
            stream.shutdown().await.expect("shutdown");
        });

        let mut stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect");
        match read_frame(&mut stream).await {
            Err(PhoenixError::Protocol(message)) => {
                assert!(
                    message.contains("truncated"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected a truncated-header error, got {other:?}"),
        }
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn clean_end_of_stream_returns_no_frame() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("empty.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind listener");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            drop(stream);
        });

        let mut stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect");
        assert!(
            read_frame(&mut stream).await.expect("clean eof").is_none(),
            "zero-byte EOF must be a clean close"
        );
        server.await.expect("server task");
    }
}
