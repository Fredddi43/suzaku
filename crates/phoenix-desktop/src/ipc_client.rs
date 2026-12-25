//! Local daemon IPC/HTTP client boundary for `phoenix-desktop`.
//!
//! [`HttpDesktopClient`] is the desktop shell's transport into `phoenixd`. It posts
//! [`RpcEnvelope<RpcRequest>`] frames to `/rpc/bin` (compact `postcard` bytes, the primary
//! path for windowed grid fetches) or to `/rpc` (JSON, for debugging and third-party tools),
//! correlates each response against its monotonically increasing `request_id`, and maps wire
//! failures onto typed [`PhoenixError`] variants.
//!
//! The [`DesktopDaemonClient`] trait is synchronous because the UI boundary is synchronous,
//! so the client decides how HTTP traffic is driven from its *calling* context: on a plain
//! thread it blocks on an owned Tokio runtime, while inside an existing runtime it hands the
//! exchange to a short-lived worker thread — entering a second runtime there would panic.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use phoenix_core::{ChangeSet, ChangeSetId, Folder, Item, ItemId, PhoenixError, Query, Result};
use phoenix_protocol::{
    LibraryStats, QueryHandle, RpcEnvelope, RpcRequest, RpcResponse, ThumbBatchFrame, ThumbRequest,
    WindowRequest, WindowResponse,
};
use reqwest::header::CONTENT_TYPE;
use tokio::runtime::{Handle, Runtime};

/// `postcard` content type used by `phoenixd`'s `/rpc/bin` endpoint.
const POSTCARD_MIME: &str = "application/octet-stream";

/// `phoenixd`'s default local listen address.
const DEFAULT_BASE_URL: &str = "http://127.0.0.1:47120";

pub trait DesktopDaemonClient: Send + Sync {
    fn call(&self, req: RpcRequest) -> Result<RpcResponse>;
}

/// Wire encoding used for daemon RPC.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RpcTransport {
    /// Compact `postcard` frames over `POST /rpc/bin` (default).
    #[default]
    Binary,
    /// Human-inspectable JSON envelopes over `POST /rpc`.
    Json,
}

/// Connection settings for [`HttpDesktopClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpDesktopClientConfig {
    /// Daemon base URL without a trailing slash.
    pub base_url: String,
    /// Wire encoding, see [`RpcTransport`].
    pub transport: RpcTransport,
    /// Per-request HTTP timeout in seconds.
    pub request_timeout_secs: u64,
}

impl Default for HttpDesktopClientConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            transport: RpcTransport::default(),
            request_timeout_secs: 30,
        }
    }
}

/// Result of [`HttpDesktopClient::open_query`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenedQuery {
    pub handle: QueryHandle,
    pub epoch: u64,
    pub total_count: u32,
}

/// Result of [`HttpDesktopClient::apply_change_set`] and [`HttpDesktopClient::undo_change_set`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeSetOutcome {
    pub id: ChangeSetId,
    pub epoch: u64,
    /// Ops applied (or undone) by the daemon.
    pub ops: u32,
}

/// Reqwest-backed daemon client using the local HTTP transport.
pub struct HttpDesktopClient {
    base_url: String,
    http: reqwest::Client,
    transport: RpcTransport,
    /// Bearer token attached to every request when the daemon requires one.
    bearer_token: Option<String>,
    /// Owned runtime, created only when the client is constructed outside a Tokio
    /// runtime. A client built inside one keeps `None` and always uses a worker thread.
    runtime: Option<Runtime>,
    next_request_id: AtomicU64,
}

impl HttpDesktopClient {
    /// Builds a binary-transport client for `base_url` with the default timeout.
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        Self::with_config(HttpDesktopClientConfig {
            base_url: base_url.into(),
            ..HttpDesktopClientConfig::default()
        })
    }

    /// Builds a client from explicit settings.
    ///
    /// Plain `http://` is accepted only for a loopback daemon (`127.0.0.1` or `[::1]`);
    /// anything else must use `https://`.
    pub fn with_config(config: HttpDesktopClientConfig) -> Result<Self> {
        let base_url = normalize_base_url(&config.base_url)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.request_timeout_secs))
            .build()
            .map_err(|e| PhoenixError::Protocol(format!("build daemon http client: {e}")))?;
        // Inside an existing runtime we must not create (or drop) another one, so the
        // embedded runtime is built only on plain threads; the builder itself runs on a
        // fresh thread to stay safe under any caller context.
        let runtime = match Handle::try_current() {
            Ok(_) => None,
            Err(_) => {
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(single_thread_runtime());
                });
                Some(
                    rx.recv()
                        .map_err(|_| {
                            PhoenixError::Protocol("desktop client runtime thread failed".into())
                        })?
                        .map_err(|e| {
                            PhoenixError::Protocol(format!("create desktop client runtime: {e}"))
                        })?,
                )
            }
        };
        Ok(Self {
            base_url,
            http,
            transport: config.transport,
            bearer_token: None,
            runtime,
            next_request_id: AtomicU64::new(1),
        })
    }

    /// Attaches `Authorization: Bearer <token>` to every request.
    ///
    /// `phoenixd` mints a per-run token and writes it to `<data-dir>/rpc.token`; callers wiring
    /// the live desktop shell to a daemon pass that token here before issuing RPCs.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// The configured bearer token, if any.
    pub fn bearer_token(&self) -> Option<&str> {
        self.bearer_token.as_deref()
    }

    pub fn transport(&self) -> RpcTransport {
        self.transport
    }

    /// Sends one request on the configured transport and returns the decoded payload.
    ///
    /// Errors carried inside an [`RpcResponse::Error`] are converted into typed
    /// [`PhoenixError`] variants instead of being returned as a response.
    pub async fn request(&self, request: RpcRequest) -> Result<RpcResponse> {
        let request_id = self.allocate_request_id();
        self.exchange(request_id, request).await
    }

    /// `Ping` — returns the daemon version string.
    pub async fn ping(&self) -> Result<String> {
        match self.request(RpcRequest::Ping).await? {
            RpcResponse::Pong { daemon_version } => Ok(daemon_version),
            other => unexpected("Pong", other),
        }
    }

    /// `GetStats` — library-wide counters and the current index epoch.
    pub async fn get_stats(&self) -> Result<LibraryStats> {
        match self.request(RpcRequest::GetStats).await? {
            RpcResponse::Stats(stats) => Ok(stats),
            other => unexpected("Stats", other),
        }
    }

    /// `ListFolders` — every folder row, ordered by parent and manual sort order.
    pub async fn list_folders(&self) -> Result<Vec<Folder>> {
        match self.request(RpcRequest::ListFolders).await? {
            RpcResponse::Folders(folders) => Ok(folders),
            other => unexpected("Folders", other),
        }
    }

    /// `OpenQuery` — registers an immutable query snapshot and returns its handle.
    pub async fn open_query(&self, query: Query) -> Result<OpenedQuery> {
        match self.request(RpcRequest::OpenQuery { query }).await? {
            RpcResponse::QueryOpened {
                handle,
                epoch,
                total_count,
            } => Ok(OpenedQuery {
                handle,
                epoch,
                total_count,
            }),
            other => unexpected("QueryOpened", other),
        }
    }

    /// `CloseQuery` — releases a query snapshot (idempotent on the daemon).
    pub async fn close_query(&self, handle: QueryHandle) -> Result<()> {
        match self.request(RpcRequest::CloseQuery { handle }).await? {
            RpcResponse::QueryClosed => Ok(()),
            other => unexpected("QueryClosed", other),
        }
    }

    /// `FetchWindow` — a slice of compact item summaries for the virtualized grid.
    pub async fn fetch_window(
        &self,
        handle: QueryHandle,
        offset: u32,
        limit: u32,
    ) -> Result<WindowResponse> {
        match self
            .request(RpcRequest::FetchWindow(WindowRequest {
                handle,
                offset,
                limit,
            }))
            .await?
        {
            RpcResponse::Window(window) => Ok(window),
            other => unexpected("Window", other),
        }
    }

    /// `FetchWindow` for the prefetch range around a visible viewport slice.
    ///
    /// `visible_end` is inclusive; the request covers one page above and two pages below as
    /// computed by [`prefetch_range`].
    pub async fn fetch_prefetch_window(
        &self,
        handle: QueryHandle,
        visible_start: u32,
        visible_end: u32,
        total: u32,
        page_size: u32,
    ) -> Result<WindowResponse> {
        let (start, end) = prefetch_range(visible_start, visible_end, total, page_size);
        self.fetch_window(handle, start, end - start).await
    }

    /// `FetchThumbs` — thumbnail bytes for the requested tier.
    pub async fn fetch_thumbs(&self, request: ThumbRequest) -> Result<ThumbBatchFrame> {
        match self.request(RpcRequest::FetchThumbs(request)).await? {
            RpcResponse::Thumbs(frame) => Ok(frame),
            other => unexpected("Thumbs", other),
        }
    }

    /// `GetItem` — the full item record.
    pub async fn get_item(&self, id: ItemId) -> Result<Item> {
        match self.request(RpcRequest::GetItem { id }).await? {
            RpcResponse::Item(item) => Ok(item),
            other => unexpected("Item", other),
        }
    }

    /// `ApplyChangeSet` — persists and applies a change set atomically.
    pub async fn apply_change_set(&self, change_set: ChangeSet) -> Result<ChangeSetOutcome> {
        match self
            .request(RpcRequest::ApplyChangeSet { change_set })
            .await?
        {
            RpcResponse::ChangeSetApplied {
                id,
                epoch,
                applied_ops,
            } => Ok(ChangeSetOutcome {
                id,
                epoch,
                ops: applied_ops,
            }),
            other => unexpected("ChangeSetApplied", other),
        }
    }

    /// `UndoChangeSet` — reverses a previously applied change set atomically.
    pub async fn undo_change_set(&self, id: ChangeSetId) -> Result<ChangeSetOutcome> {
        match self.request(RpcRequest::UndoChangeSet { id }).await? {
            RpcResponse::ChangeSetUndone {
                id,
                epoch,
                undone_ops,
            } => Ok(ChangeSetOutcome {
                id,
                epoch,
                ops: undone_ops,
            }),
            other => unexpected("ChangeSetUndone", other),
        }
    }

    fn allocate_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// Adds the configured bearer token, if any, to an outgoing request.
    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.bearer_token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    async fn exchange(&self, request_id: u64, payload: RpcRequest) -> Result<RpcResponse> {
        let envelope = RpcEnvelope {
            request_id,
            payload,
        };
        match self.transport {
            RpcTransport::Binary => self.exchange_binary(envelope).await,
            RpcTransport::Json => self.exchange_json(envelope).await,
        }
    }

    async fn exchange_binary(&self, envelope: RpcEnvelope<RpcRequest>) -> Result<RpcResponse> {
        let request_id = envelope.request_id;
        let url = self.endpoint("/rpc/bin");
        let body = postcard::to_allocvec(&envelope)
            .map_err(|e| PhoenixError::Protocol(format!("encode postcard rpc request: {e}")))?;
        let response = self
            .authorize(
                self.http
                    .post(&url)
                    .header(CONTENT_TYPE, POSTCARD_MIME)
                    .body(body),
            )
            .send()
            .await
            .map_err(|e| PhoenixError::Protocol(format!("rpc request to {url} failed: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            return Err(PhoenixError::Protocol(format!(
                "rpc request to {url} returned {status}: {detail}"
            )));
        }
        let bytes = response.bytes().await.map_err(|e| {
            PhoenixError::Protocol(format!("read postcard rpc response from {url}: {e}"))
        })?;
        let envelope: RpcEnvelope<RpcResponse> = postcard::from_bytes(&bytes).map_err(|e| {
            PhoenixError::Protocol(format!("decode postcard rpc response from {url}: {e}"))
        })?;
        correlate(request_id, envelope)
    }

    async fn exchange_json(&self, envelope: RpcEnvelope<RpcRequest>) -> Result<RpcResponse> {
        let request_id = envelope.request_id;
        let url = self.endpoint("/rpc");
        let response = self
            .authorize(self.http.post(&url).json(&envelope))
            .send()
            .await
            .map_err(|e| PhoenixError::Protocol(format!("rpc request to {url} failed: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            return Err(PhoenixError::Protocol(format!(
                "rpc request to {url} returned {status}: {detail}"
            )));
        }
        let envelope: RpcEnvelope<RpcResponse> = response.json().await.map_err(|e| {
            PhoenixError::Protocol(format!("decode json rpc response from {url}: {e}"))
        })?;
        correlate(request_id, envelope)
    }

    /// Drives `future` to completion on a fresh runtime owned by a short-lived worker
    /// thread, so the caller may be inside a Tokio runtime without entering another one.
    fn run_on_worker_thread<F>(future: F) -> Result<RpcResponse>
    where
        F: Future<Output = Result<RpcResponse>> + Send,
    {
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let runtime = single_thread_runtime().map_err(|e| {
                        PhoenixError::Protocol(format!("create worker runtime: {e}"))
                    })?;
                    runtime.block_on(future)
                })
                .join()
                .map_err(|_| {
                    PhoenixError::Protocol("desktop client worker thread panicked".into())
                })?
        })
    }
}

impl DesktopDaemonClient for HttpDesktopClient {
    fn call(&self, req: RpcRequest) -> Result<RpcResponse> {
        let request_id = self.allocate_request_id();
        let future = self.exchange(request_id, req);
        // The *calling* context decides, not the construction context: entering an owned
        // runtime from within another one panics, and a client may well be built on a plain
        // thread and then used from an async task.
        match (Handle::try_current(), &self.runtime) {
            (Err(_), Some(runtime)) => runtime.block_on(future),
            _ => Self::run_on_worker_thread(future),
        }
    }
}

impl Drop for HttpDesktopClient {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        if Handle::try_current().is_ok() {
            // Waiting for a runtime's blocking pool is prohibited inside another runtime
            // (it panics); `shutdown_background` is the documented safe teardown there.
            runtime.shutdown_background();
        } else {
            drop(runtime);
        }
    }
}

/// Builds a minimal Tokio runtime for the client.
///
/// One worker thread is enough for daemon RPC and keeps the thread footprint of the
/// short-lived per-call worker runtimes low; the multi-thread scheduler still allows
/// concurrent [`Runtime::block_on`] calls from several plain threads.
fn single_thread_runtime() -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
}

/// Computes the window to prefetch around a visible viewport slice.
///
/// The returned range is half-open (`start..end`) and always satisfies
/// `start <= end <= total`. `visible_start`/`visible_end` are inclusive item indices; the
/// window adds one page above the viewport and two pages below it, so scrolling stays ahead
/// of the visible slice without over-fetching the whole library.
pub fn prefetch_range(
    visible_start: u32,
    visible_end: u32,
    total: u32,
    page_size: u32,
) -> (u32, u32) {
    // An empty library, or a viewport entirely past the end, needs no items at all.
    if total == 0 || visible_start >= total {
        return (total, total);
    }
    let last_visible = visible_end.max(visible_start).min(total - 1);
    let start = visible_start.saturating_sub(page_size);
    let end = last_visible
        .saturating_add(1)
        .saturating_add(page_size.saturating_mul(2))
        .min(total);
    (start, end)
}

/// Converts an [`RpcResponse::Error`] code into the matching typed error.
fn remote_error(code: &str, message: String) -> PhoenixError {
    match code {
        "not_found" => PhoenixError::NotFound(message),
        "invalid_input" => PhoenixError::InvalidInput(message),
        "storage" => PhoenixError::Storage(message),
        "io" => PhoenixError::Io(std::io::Error::other(message)),
        "unauthorized" => PhoenixError::Unauthorized(message),
        "read_only" => PhoenixError::ReadOnly(message),
        "unsupported" => PhoenixError::Unsupported(message),
        _ => PhoenixError::Protocol(format!("remote rpc error {code}: {message}")),
    }
}

/// Checks request/response correlation and unwraps typed daemon errors.
fn correlate(request_id: u64, envelope: RpcEnvelope<RpcResponse>) -> Result<RpcResponse> {
    if envelope.request_id != request_id {
        return Err(PhoenixError::Protocol(format!(
            "rpc response correlation mismatch: sent {request_id}, received {}",
            envelope.request_id
        )));
    }
    match envelope.payload {
        RpcResponse::Error { code, message } => Err(remote_error(&code, message)),
        payload => Ok(payload),
    }
}

/// Shorthand for the "daemon answered with a different variant" protocol error.
fn unexpected<T>(expected: &str, response: RpcResponse) -> Result<T> {
    Err(PhoenixError::Protocol(format!(
        "expected {expected} response, got {response:?}"
    )))
}

/// Validates the base URL: plain `http` only for a loopback daemon, `https` otherwise.
fn normalize_base_url(raw: &str) -> Result<String> {
    let url = raw.trim().trim_end_matches('/');
    if url.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "daemon base URL must not be empty".into(),
        ));
    }
    if let Some(rest) = url.strip_prefix("https://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.is_empty() || authority.contains('@') {
            return Err(PhoenixError::InvalidInput(format!(
                "daemon base URL has no usable host: {raw}"
            )));
        }
        return Ok(url.to_string());
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return Err(PhoenixError::InvalidInput(format!(
            "daemon base URL must start with http:// (loopback) or https://: {raw}"
        )));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if is_loopback_http_authority(authority) {
        Ok(url.to_string())
    } else {
        Err(PhoenixError::InvalidInput(format!(
            "plain http is only allowed for the loopback daemon; use https for {raw}"
        )))
    }
}

/// Structural loopback check: `127.0.0.1` or `[::1]` with an optional numeric port, no
/// userinfo, no lookalike hosts.
fn is_loopback_http_authority(authority: &str) -> bool {
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix("[::1]") {
        if rest.is_empty() {
            ("[::1]", None)
        } else if let Some(port) = rest.strip_prefix(':') {
            ("[::1]", Some(port))
        } else {
            return false;
        }
    } else {
        match authority.split_once(':') {
            None => (authority, None),
            Some((host, port)) => (host, Some(port)),
        }
    };
    let loopback_host = host == "127.0.0.1" || host == "[::1]";
    let valid_port =
        port.is_none_or(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()));
    loopback_host && valid_port
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{ChangeOp, ChangeSetState};
    use phoenix_protocol::ThumbTier;
    use phoenixd::state::DaemonState;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Scratch Eagle library that removes itself on drop.
    struct TempLibrary {
        path: PathBuf,
    }

    impl TempLibrary {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "phoenix-desktop-ipc-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create fixture root");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempLibrary {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Synthetic Eagle library: one folder and 30 items, enough for three 10-item pages.
    fn fixture_library() -> TempLibrary {
        let library = TempLibrary::new();
        let root = library.path();
        std::fs::create_dir_all(root.join("images")).expect("create images dir");
        std::fs::write(
            root.join("metadata.json"),
            r#"{"folders":[{"id":"FOLDERINBOX01","name":"Inbox"}]}"#,
        )
        .expect("write root metadata");
        for i in 1..=30u32 {
            let info = root.join(format!("images/ITEM{i:09}.info"));
            std::fs::create_dir_all(&info).expect("create item dir");
            std::fs::write(
                info.join("metadata.json"),
                format!(
                    r#"{{"id":"ITEM{i:09}","name":"item-{i:02}","ext":"jpg","size":{},"width":64,"height":48,"btime":{i},"mtime":{i},"folders":["FOLDERINBOX01"]}}"#,
                    100 + i
                ),
            )
            .expect("write item metadata");
        }
        library
    }

    fn client_for(base_url: String, transport: RpcTransport) -> HttpDesktopClient {
        HttpDesktopClient::with_config(HttpDesktopClientConfig {
            base_url,
            transport,
            request_timeout_secs: 30,
        })
        .expect("build desktop client")
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|at| at + 4)
    }

    /// Reads one HTTP/1.1 request: `(head, body)`, honouring `Content-Length`.
    async fn read_request(socket: &mut TcpStream) -> Option<(String, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(at) = find_header_end(&buf) {
                break at;
            }
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < head_end + content_length {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some((head, buf[head_end..head_end + content_length].to_vec()))
    }

    async fn write_response(socket: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(body).await;
        let _ = socket.flush().await;
    }

    /// Extracts `request_id` from the client's compact JSON envelope.
    fn json_request_id(body: &[u8]) -> Option<u64> {
        let text = std::str::from_utf8(body).ok()?;
        let rest = text.split("\"request_id\":").nth(1)?;
        let digits: String = rest
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    }

    /// Serves the daemon's RPC protocol over real loopback HTTP.
    ///
    /// `axum` is not a direct dependency of `phoenix-desktop` (and manifests are out of scope
    /// for this task), so the test harness speaks HTTP/1.1 itself and dispatches `/rpc/bin`
    /// straight into the real [`DaemonState::handle_rpc`], which is exactly what the axum
    /// router does. `/rpc` answers the JSON transport's `Ping` probe.
    async fn handle_connection(mut socket: TcpStream, state: DaemonState) {
        let Some((head, body)) = read_request(&mut socket).await else {
            return;
        };
        let path = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default()
            .to_string();
        match path.as_str() {
            "/rpc/bin" => {
                let Ok(envelope) = postcard::from_bytes::<RpcEnvelope<RpcRequest>>(&body) else {
                    write_response(&mut socket, "400 Bad Request", POSTCARD_MIME, b"bad-frame")
                        .await;
                    return;
                };
                let reply = RpcEnvelope {
                    request_id: envelope.request_id,
                    payload: state.handle_rpc(envelope.payload),
                };
                let Ok(bytes) = postcard::to_allocvec(&reply) else {
                    return;
                };
                write_response(&mut socket, "200 OK", POSTCARD_MIME, &bytes).await;
            }
            "/rpc" => {
                let request_id = json_request_id(&body).unwrap_or_default();
                let reply = format!(
                    r#"{{"request_id":{request_id},"payload":{{"Pong":{{"daemon_version":"mock"}}}}}}"#
                );
                write_response(&mut socket, "200 OK", "application/json", reply.as_bytes()).await;
            }
            _ => write_response(&mut socket, "404 Not Found", "application/json", b"{}").await,
        }
    }

    /// Adopts the fixture into an in-memory daemon and serves it on an ephemeral loopback
    /// port from a dedicated thread with its own runtime.
    fn spawn_daemon_server() -> SocketAddr {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let state = DaemonState::open_in_memory().expect("open in-memory daemon");
            let library = fixture_library();
            state
                .adopt_eagle_library(library.path())
                .expect("adopt fixture library");
            // The fixture is on disk; the adopted rows are not, so drop it before serving.
            drop(library);
            let runtime = tokio::runtime::Runtime::new().expect("daemon test runtime");
            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind loopback");
                tx.send(listener.local_addr().expect("listen addr"))
                    .expect("send listen addr");
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        return;
                    };
                    let state = state.clone();
                    tokio::spawn(async move { handle_connection(socket, state).await });
                }
            });
        });
        rx.recv().expect("daemon listen address")
    }

    async fn exercise_full_round_trip() {
        let addr = spawn_daemon_server();
        let client = client_for(format!("http://{addr}"), RpcTransport::Binary);

        let version = client.ping().await.expect("ping");
        assert!(!version.is_empty());
        assert_eq!(client.transport(), RpcTransport::Binary);

        let stats = client.get_stats().await.expect("stats");
        assert_eq!(stats.total_items, 30);
        assert_eq!(stats.total_folders, 1);
        assert_eq!(stats.total_tags, 0);
        assert!(stats.epoch > 0);

        let folders = client.list_folders().await.expect("folders");
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "Inbox");

        let opened = client
            .open_query(Query::default())
            .await
            .expect("open query");
        assert_eq!(opened.total_count, 30);
        assert!(opened.epoch > 0);

        let head = client
            .fetch_window(opened.handle, 0, 10)
            .await
            .expect("head window");
        assert_eq!(head.handle, opened.handle);
        assert_eq!(head.total_count, 30);
        assert_eq!(head.offset, 0);
        assert_eq!(head.items.len(), 10);

        let tail = client
            .fetch_window(opened.handle, 25, 10)
            .await
            .expect("tail window");
        assert_eq!(tail.offset, 25);
        assert_eq!(tail.items.len(), 5);

        let beyond = client
            .fetch_window(opened.handle, 100, 10)
            .await
            .expect("beyond window");
        assert!(beyond.items.is_empty());

        let first = &head.items[0];
        let item = client.get_item(first.id).await.expect("get item");
        assert_eq!(item.id, first.id);
        assert_eq!(item.name, first.name);

        let thumbs = client
            .fetch_thumbs(ThumbRequest {
                tier: ThumbTier::T0ThumbHash,
                item_ids: vec![first.id],
            })
            .await
            .expect("fetch thumbs");
        assert_eq!(thumbs.tier, ThumbTier::T0ThumbHash);
        // The fixture has no ThumbHash payload, so the daemon reports no T0 entries.
        assert!(thumbs.entries.is_empty());

        let (start, end) = prefetch_range(0, 9, opened.total_count, 10);
        assert_eq!((start, end), (0, 30));
        let prefetched = client
            .fetch_prefetch_window(opened.handle, 0, 9, opened.total_count, 10)
            .await
            .expect("prefetch window");
        assert_eq!(prefetched.items.len(), 30);

        let change_set = ChangeSet {
            id: ChangeSetId(1),
            summary: "rate the head item".into(),
            actor: "desktop".into(),
            created_at_ms: 1,
            state: ChangeSetState::Proposed,
            ops: vec![ChangeOp::SetRating {
                item_id: first.id,
                rating: 4,
            }],
        };
        let applied = client
            .apply_change_set(change_set)
            .await
            .expect("apply change set");
        assert_eq!(applied.id, ChangeSetId(1));
        assert_eq!(applied.ops, 1);
        assert_eq!(
            client.get_item(first.id).await.expect("rated item").rating,
            4
        );

        let undone = client
            .undo_change_set(ChangeSetId(1))
            .await
            .expect("undo change set");
        assert_eq!(undone.id, ChangeSetId(1));
        assert_eq!(undone.ops, 1);
        assert!(undone.epoch >= applied.epoch);
        assert_eq!(
            client
                .get_item(first.id)
                .await
                .expect("restored item")
                .rating,
            0
        );

        client
            .close_query(opened.handle)
            .await
            .expect("close query");
        let closed = client
            .fetch_window(opened.handle, 0, 10)
            .await
            .expect_err("closed handle must fail");
        assert!(matches!(closed, PhoenixError::NotFound(_)));

        let missing = client
            .get_item(ItemId(999_999))
            .await
            .expect_err("missing item must fail");
        assert!(matches!(missing, PhoenixError::NotFound(_)));
    }

    #[tokio::test]
    async fn binary_transport_round_trips_every_helper() {
        exercise_full_round_trip().await;
    }

    #[tokio::test]
    async fn json_transport_round_trips_ping() {
        let addr = spawn_daemon_server();
        let client = client_for(format!("http://{addr}"), RpcTransport::Json);
        assert_eq!(client.transport(), RpcTransport::Json);
        assert_eq!(client.ping().await.expect("json ping"), "mock");
    }

    /// Records the request head of one binary and one JSON call: both must declare the wire
    /// content type and attach the configured bearer token.
    #[tokio::test]
    async fn requests_carry_content_type_and_optional_bearer_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let mut heads = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let Some((head, body)) = read_request(&mut socket).await else {
                    break;
                };
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default()
                    .to_string();
                if path == "/rpc/bin" {
                    let envelope = postcard::from_bytes::<RpcEnvelope<RpcRequest>>(&body)
                        .expect("decode binary request");
                    let reply = RpcEnvelope {
                        request_id: envelope.request_id,
                        payload: RpcResponse::Pong {
                            daemon_version: "binary".into(),
                        },
                    };
                    let bytes = postcard::to_allocvec(&reply).expect("encode reply");
                    write_response(&mut socket, "200 OK", POSTCARD_MIME, &bytes).await;
                } else {
                    let request_id = json_request_id(&body).unwrap_or_default();
                    let reply = format!(
                        r#"{{"request_id":{request_id},"payload":{{"Pong":{{"daemon_version":"json"}}}}}}"#
                    );
                    write_response(&mut socket, "200 OK", "application/json", reply.as_bytes())
                        .await;
                }
                heads.push(head);
            }
            heads
        });

        let binary =
            client_for(format!("http://{addr}"), RpcTransport::Binary).with_bearer_token("t0ken");
        assert_eq!(binary.bearer_token(), Some("t0ken"));
        assert_eq!(binary.ping().await.expect("binary ping"), "binary");

        let json =
            client_for(format!("http://{addr}"), RpcTransport::Json).with_bearer_token("t0ken");
        assert_eq!(json.ping().await.expect("json ping"), "json");

        let heads = server.await.expect("server task");
        assert_eq!(heads.len(), 2, "expected one binary and one JSON request");

        let binary_head = heads
            .iter()
            .find(|head| head.starts_with("POST /rpc/bin"))
            .expect("binary request head")
            .to_ascii_lowercase();
        assert!(
            binary_head.contains("content-type: application/octet-stream"),
            "binary request must declare postcard: {binary_head}"
        );
        assert!(
            binary_head.contains("authorization: bearer t0ken"),
            "binary request must carry the bearer token: {binary_head}"
        );

        let json_head = heads
            .iter()
            .find(|head| head.starts_with("POST /rpc "))
            .expect("json request head")
            .to_ascii_lowercase();
        assert!(
            json_head.contains("content-type: application/json"),
            "json request must declare json: {json_head}"
        );
        assert!(
            json_head.contains("authorization: bearer t0ken"),
            "json request must carry the bearer token: {json_head}"
        );
    }

    #[test]
    fn sync_call_is_safe_outside_and_inside_a_runtime() {
        let addr = spawn_daemon_server();
        let client = client_for(format!("http://{addr}"), RpcTransport::Binary);

        // Built and used on a plain thread: the client owns a runtime and blocks on it.
        match client
            .call(RpcRequest::Ping)
            .expect("ping outside a runtime")
        {
            RpcResponse::Pong { daemon_version } => assert!(!daemon_version.is_empty()),
            other => panic!("expected Pong, got {other:?}"),
        }

        // The same client from inside a runtime must hand off instead of nesting runtimes.
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            match client
                .call(RpcRequest::GetStats)
                .expect("stats inside a runtime")
            {
                RpcResponse::Stats(stats) => assert_eq!(stats.total_items, 30),
                other => panic!("expected Stats, got {other:?}"),
            }
        });

        // A client built inside a runtime owns no runtime at all; calls outside still work.
        let runtime_built =
            runtime.block_on(async { client_for(format!("http://{addr}"), RpcTransport::Binary) });
        match runtime_built
            .call(RpcRequest::Ping)
            .expect("ping with runtime-less client")
        {
            RpcResponse::Pong { .. } => {}
            other => panic!("expected Pong, got {other:?}"),
        }
    }

    #[test]
    fn prefetch_range_fetches_one_page_above_and_two_below() {
        assert_eq!(prefetch_range(100, 149, 1_000, 50), (50, 250));
        assert_eq!(prefetch_range(0, 19, 1_000, 50), (0, 120));
        assert_eq!(prefetch_range(950, 999, 1_000, 50), (900, 1_000));
    }

    #[test]
    fn prefetch_range_clamps_degenerate_inputs() {
        assert_eq!(prefetch_range(0, 0, 0, 50), (0, 0));
        assert_eq!(prefetch_range(10, 20, 100, 0), (10, 21));
        // A viewport entirely past the end asks for nothing.
        assert_eq!(prefetch_range(200, 210, 100, 10), (100, 100));
        // An inverted viewport is normalised to its start index.
        assert_eq!(prefetch_range(10, 5, 100, 10), (0, 31));

        for (start, end, total, page) in [
            (0u32, 0u32, 0u32, 50u32),
            (3, 7, 5, 2),
            (u32::MAX - 1, u32::MAX, u32::MAX, 100),
        ] {
            let (lo, hi) = prefetch_range(start, end, total, page);
            assert!(
                lo <= hi && hi <= total,
                "invalid window {lo}..{hi} for {start}..{end} of {total} (page {page})"
            );
        }
    }

    #[test]
    fn config_accepts_loopback_http_and_https_but_rejects_public_plain_http() {
        assert!(HttpDesktopClient::new("http://127.0.0.1:47120").is_ok());
        assert!(HttpDesktopClient::new("http://[::1]:47120").is_ok());
        assert!(HttpDesktopClient::new("http://127.0.0.1:47120/").is_ok());
        assert!(HttpDesktopClient::new("https://phoenix.example").is_ok());
        assert!(HttpDesktopClient::new("http://192.168.1.20:47120").is_err());
        assert!(HttpDesktopClient::new("http://127.0.0.1.evil.example:47120").is_err());
        assert!(HttpDesktopClient::new("ftp://127.0.0.1:47120").is_err());
        assert!(HttpDesktopClient::new("").is_err());
    }
}
