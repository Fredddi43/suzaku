//! [`ProviderClient`]: sends the requests [`crate::wire`] builds, for any registry provider.
//!
//! Calls block (they run on the crate's own Tokio runtime, never on a caller's), so the desktop
//! app invokes them from worker threads. Credentials only travel in headers; any provider error
//! text is scrubbed of the key before it becomes an error message.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use phoenix_core::{PhoenixError, Result};
use reqwest::StatusCode;

use crate::llm::{ChatMessage, ToolDefinition, block_on, http_client, runtime_handle};
use crate::providers::{self, ProviderSpec};
use crate::stream::{SseParser, StreamAccumulator};
use crate::wire::{
    self, ChatOptions, Endpoint, HttpRequest, Method, ModelInfo, build_chat_request,
    build_embeddings_request, build_key_check_request, build_models_request, error_message,
    parse_chat_response, parse_embeddings_response, parse_models_response,
};

const CHAT_TIMEOUT: Duration = Duration::from_secs(120);
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// No provider response (a model list, an error body, a whole streamed reply) is larger than this.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// A streamed reply that takes longer than this in total is abandoned, however slowly it drips.
const STREAM_DEADLINE: Duration = Duration::from_secs(15 * 60);

/// What a successful connection test found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionReport {
    /// A one-line human summary ("Connected: 42 models").
    pub summary: String,
    /// The models the test listed, when it listed any.
    pub models: Vec<ModelInfo>,
}

/// Why a chat call failed, in terms the assistant can explain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatErrorKind {
    /// 401 / 403: the key is missing, wrong, revoked or lacks access.
    BadKey,
    /// 429: too many requests, or the account's quota is used up.
    RateLimit,
    /// 404, or a 400 that says the model does not exist.
    ModelMissing,
    /// The model rejected the tools parameter: retry with the JSON fallback.
    ToolsUnsupported,
    /// Could not reach the provider (offline, refused, timed out).
    Network,
    /// 5xx.
    Server,
    /// The request was refused before it was sent (no key, image gate, bad URL).
    Refused,
    Other,
}

/// A failed chat call: a kind to branch on and the provider's own words (key scrubbed).
#[derive(Debug, Clone)]
pub struct ChatError {
    pub kind: ChatErrorKind,
    pub status: Option<u16>,
    pub detail: String,
    /// Seconds from a `Retry-After` header, when the provider sent one.
    pub retry_after: Option<u64>,
}

impl fmt::Display for ChatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl ChatError {
    fn new(kind: ChatErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            detail: detail.into(),
            retry_after: None,
        }
    }

    /// Classifies an HTTP failure from its status and body.
    pub fn from_http(status: u16, body: &str, retry_after: Option<u64>, key: Option<&str>) -> Self {
        if (300..400).contains(&status) {
            return Self {
                kind: ChatErrorKind::Other,
                status: Some(status),
                detail: REDIRECT_DETAIL.to_string(),
                retry_after: None,
            };
        }
        let detail = scrub(
            &error_message(body).unwrap_or_else(|| body.trim().chars().take(300).collect()),
            key,
        );
        let lower = detail.to_ascii_lowercase();
        let model_words = lower.contains("model")
            && (lower.contains("not found")
                || lower.contains("does not exist")
                || lower.contains("unknown")
                || lower.contains("invalid model")
                || lower.contains("not available")
                || lower.contains("no such model"));
        let tools_words = (lower.contains("tool") || lower.contains("function"))
            && (lower.contains("not support")
                || lower.contains("unsupported")
                || lower.contains("does not support")
                || lower.contains("not available"));
        let kind = match status {
            401 | 403 => ChatErrorKind::BadKey,
            429 => ChatErrorKind::RateLimit,
            404 => ChatErrorKind::ModelMissing,
            400 | 422 if tools_words => ChatErrorKind::ToolsUnsupported,
            400 | 422 if model_words => ChatErrorKind::ModelMissing,
            500..=599 => ChatErrorKind::Server,
            _ => ChatErrorKind::Other,
        };
        Self {
            kind,
            status: Some(status),
            detail,
            retry_after,
        }
    }

    /// A sentence for the user: what went wrong and what to do.
    pub fn user_message(&self, provider: &str, model: &str) -> String {
        let said = if self.detail.trim().is_empty() {
            String::new()
        } else {
            format!(" The provider said: {}", self.detail.trim())
        };
        match self.kind {
            ChatErrorKind::BadKey => format!(
                "{provider} did not accept the API key. Check it in Settings → AI Models (Edit the provider and paste the key again).{said}"
            ),
            ChatErrorKind::RateLimit => format!(
                "{provider} says you are sending too many requests or are out of quota.{} Try again in a moment, or check the plan and billing.{said}",
                self.retry_after.map_or(String::new(), |s| format!(
                    " It asks you to wait about {s} s."
                ))
            ),
            ChatErrorKind::ModelMissing => format!(
                "{provider} does not have a model called “{model}”. Pick another in Settings → AI Models → Task models (Fetch models lists what the account can use).{said}"
            ),
            ChatErrorKind::ToolsUnsupported => {
                format!("{model} on {provider} cannot use tools.{said}")
            }
            ChatErrorKind::Network => format!(
                "Could not reach {provider}: {}. Check the connection and the base URL.",
                self.detail
            ),
            ChatErrorKind::Server => format!(
                "{provider} had a server error ({}). Try again shortly.{said}",
                self.status.unwrap_or(0)
            ),
            ChatErrorKind::Refused => self.detail.clone(),
            ChatErrorKind::Other => format!("{provider} could not answer.{said}"),
        }
    }
}

impl From<PhoenixError> for ChatError {
    fn from(error: PhoenixError) -> Self {
        let text = error.to_string();
        let kind = match &error {
            PhoenixError::InvalidInput(_) | PhoenixError::Unsupported(_) => ChatErrorKind::Refused,
            PhoenixError::Unauthorized(_) => ChatErrorKind::BadKey,
            PhoenixError::Protocol(m)
                if m.starts_with("could not connect")
                    || m.starts_with("timed out")
                    || m.starts_with("request failed") =>
            {
                ChatErrorKind::Network
            }
            _ => ChatErrorKind::Other,
        };
        let detail = match error {
            PhoenixError::InvalidInput(m)
            | PhoenixError::Unsupported(m)
            | PhoenixError::Protocol(m)
            | PhoenixError::Unauthorized(m) => m,
            _ => text,
        };
        ChatError::new(kind, detail)
    }
}

/// A finished (or stopped) streamed turn.
#[derive(Debug, Clone)]
pub struct StreamOutcome {
    pub message: ChatMessage,
    /// The caller cancelled: `message` holds what had arrived.
    pub cancelled: bool,
}

enum StreamItem {
    Head {
        status: u16,
        event_stream: bool,
        retry_after: Option<u64>,
    },
    Chunk(Vec<u8>),
    End,
    Failed(String),
}

/// One account's client. Images are refused unless [`Self::with_images_allowed`] says the user
/// chose this account for vision work (or the endpoint is this machine).
#[derive(Clone)]
pub struct ProviderClient {
    spec: &'static ProviderSpec,
    base_url: String,
    api_key: Option<String>,
    session_id: String,
    images_allowed: bool,
}

impl fmt::Debug for ProviderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderClient")
            .field("provider", &self.spec.id)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("images_allowed", &self.images_allowed)
            .finish()
    }
}

impl ProviderClient {
    /// A client for `spec` at `base_url` (empty means the registry default).
    pub fn new(spec: &'static ProviderSpec, base_url: &str, api_key: Option<String>) -> Self {
        let base_url = if base_url.trim().is_empty() {
            spec.base_url
        } else {
            base_url.trim()
        };
        Self {
            spec,
            base_url: base_url.to_string(),
            api_key: api_key
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty()),
            session_id: new_session_id(),
            // Loopback endpoints are this machine: the privacy default only guards remote hosts.
            images_allowed: providers::is_loopback_url(base_url),
        }
    }

    /// Allows (or refuses) image content for this client.
    pub fn with_images_allowed(mut self, allowed: bool) -> Self {
        self.images_allowed = allowed || providers::is_loopback_url(&self.base_url);
        self
    }

    pub fn spec(&self) -> &'static ProviderSpec {
        self.spec
    }

    fn endpoint(&self) -> Endpoint<'_> {
        Endpoint {
            spec: self.spec,
            base_url: &self.base_url,
            api_key: self.api_key.as_deref(),
            session_id: Some(&self.session_id),
        }
    }

    /// Sends one chat turn (with optional tools) and returns the assistant message.
    pub fn complete_with_tools(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        options: ChatOptions,
    ) -> Result<ChatMessage> {
        let request = build_chat_request(
            &self.endpoint(),
            model,
            messages,
            tools,
            options,
            self.images_allowed,
        )?;
        let text = self.send(&request, CHAT_TIMEOUT)?;
        parse_chat_response(self.spec.family, &text)
    }

    /// Sends one chat turn and streams the reply: `on_delta` gets each piece of text as it
    /// arrives. `cancel` stops the request (the text so far is returned). A provider that ignores
    /// `stream` and answers with plain JSON still works: its text arrives as one delta.
    pub fn chat_stream(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        options: ChatOptions,
        cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(&str),
    ) -> std::result::Result<StreamOutcome, ChatError> {
        let options = ChatOptions {
            stream: true,
            ..options
        };
        let request = build_chat_request(
            &self.endpoint(),
            model,
            messages,
            tools,
            options,
            self.images_allowed,
        )?;
        self.check_destination(&request)?;
        let family = self.spec.family;
        let (tx, rx) = mpsc::channel::<StreamItem>();
        let mut builder = http_client().post(&request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = &request.body {
            builder = builder.body(body.to_string());
        }
        builder = builder.header("accept", "text/event-stream, application/json");
        let task = runtime_handle().spawn(async move {
            let response = match tokio::time::timeout(CHAT_TIMEOUT, builder.send()).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    let _ = tx.send(StreamItem::Failed(net_text(&e)));
                    return;
                }
                Err(_) => {
                    let _ = tx.send(StreamItem::Failed("timed out".to_string()));
                    return;
                }
            };
            let status = response.status().as_u16();
            let event_stream = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("text/event-stream"));
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            if tx
                .send(StreamItem::Head {
                    status,
                    event_stream,
                    retry_after,
                })
                .is_err()
            {
                return;
            }
            let mut response = response;
            loop {
                match tokio::time::timeout(CHAT_TIMEOUT, response.chunk()).await {
                    Ok(Ok(Some(chunk))) => {
                        if tx.send(StreamItem::Chunk(chunk.to_vec())).is_err() {
                            return;
                        }
                    }
                    Ok(Ok(None)) => {
                        let _ = tx.send(StreamItem::End);
                        return;
                    }
                    Ok(Err(e)) => {
                        let _ = tx.send(StreamItem::Failed(net_text(&e)));
                        return;
                    }
                    Err(_) => {
                        let _ = tx.send(StreamItem::Failed(
                            "timed out waiting for the reply".to_string(),
                        ));
                        return;
                    }
                }
            }
        });

        let key = self.api_key.clone();
        let mut head: Option<(u16, bool, Option<u64>)> = None;
        let mut parser = SseParser::new();
        let mut acc = StreamAccumulator::new(family);
        let mut body: Vec<u8> = Vec::new();
        let mut cancelled = false;
        let started = std::time::Instant::now();
        let mut received = 0usize;
        loop {
            if started.elapsed() > STREAM_DEADLINE {
                task.abort();
                return Err(ChatError::new(
                    ChatErrorKind::Network,
                    "the reply took more than 15 minutes and was abandoned",
                ));
            }
            if cancel.load(Ordering::Relaxed) {
                task.abort();
                cancelled = true;
                break;
            }
            let item = match rx.recv_timeout(Duration::from_millis(80)) {
                Ok(item) => item,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match item {
                StreamItem::Head {
                    status,
                    event_stream,
                    retry_after,
                } => head = Some((status, event_stream, retry_after)),
                StreamItem::Chunk(bytes) => {
                    received += bytes.len();
                    if received > MAX_BODY_BYTES {
                        task.abort();
                        return Err(ChatError::new(
                            ChatErrorKind::Other,
                            "the reply is larger than 16 MB: refusing to read more",
                        ));
                    }
                    match head {
                        Some((status, true, _)) if (200..300).contains(&status) => {
                            let events = parser.push(&bytes).map_err(ChatError::from)?;
                            for event in events {
                                if let Some(delta) = acc.feed(&event).map_err(|e| {
                                    ChatError::new(
                                        ChatErrorKind::Other,
                                        scrub(&e.to_string(), key.as_deref()),
                                    )
                                })? {
                                    on_delta(&delta);
                                }
                            }
                            if acc.is_done() {
                                task.abort();
                                break;
                            }
                        }
                        _ => body.extend_from_slice(&bytes),
                    }
                }
                StreamItem::Failed(reason) => {
                    let mut err = ChatError::from(PhoenixError::Protocol(reason));
                    err.detail = scrub(&err.detail, key.as_deref());
                    return Err(err);
                }
                StreamItem::End => break,
            }
        }
        let Some((status, event_stream, retry_after)) = head else {
            if cancelled {
                return Ok(StreamOutcome {
                    message: acc.finish(),
                    cancelled: true,
                });
            }
            return Err(ChatError::new(
                ChatErrorKind::Network,
                "the connection closed before the provider answered",
            ));
        };
        if !(200..300).contains(&status) {
            return Err(ChatError::from_http(
                status,
                &String::from_utf8_lossy(&body),
                retry_after,
                key.as_deref(),
            ));
        }
        if event_stream {
            if !cancelled
                && let Some(event) = parser.finish()
                && let Some(delta) = acc.feed(&event).map_err(|e| {
                    ChatError::new(ChatErrorKind::Other, scrub(&e.to_string(), key.as_deref()))
                })?
            {
                on_delta(&delta);
            }
            return Ok(StreamOutcome {
                message: acc.finish(),
                cancelled,
            });
        }
        // The provider ignored `stream` and sent one JSON document.
        let message = parse_chat_response(family, &String::from_utf8_lossy(&body))
            .map_err(ChatError::from)?;
        if !message.content.is_empty() {
            on_delta(&message.content);
        }
        Ok(StreamOutcome {
            message,
            cancelled: false,
        })
    }

    /// Embeds `inputs`, one vector each.
    pub fn embed(&self, model: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let request = build_embeddings_request(&self.endpoint(), model, inputs)?;
        let text = self.send(&request, CHAT_TIMEOUT)?;
        parse_embeddings_response(&text)
    }

    /// Lists the provider's models. Empty (not an error) when the provider has no list.
    pub fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let Some(request) = build_models_request(&self.endpoint())? else {
            return Ok(Vec::new());
        };
        let text = self.send(&request, CHECK_TIMEOUT)?;
        parse_models_response(self.spec, &text)
    }

    /// Tests the account: proves the key where the provider has a cheap authenticated call,
    /// otherwise sends a fixed one-word chat to `model`. Nothing from the library is sent.
    pub fn test_connection(&self, model: Option<&str>) -> Result<ConnectionReport> {
        let ep = self.endpoint();
        if let Some(request) = build_key_check_request(&ep)? {
            let text = self.send(&request, CHECK_TIMEOUT)?;
            // A model-list check also yields the list; a bare key check yields nothing.
            let models = if request
                .url
                .starts_with(&self.spec.models_url_resolved(&self.base_url))
            {
                parse_models_response(self.spec, &text).unwrap_or_default()
            } else {
                Vec::new()
            };
            let summary = if models.is_empty() {
                "Connected: the key was accepted".to_string()
            } else {
                format!("Connected: {} model(s) available", models.len())
            };
            return Ok(ConnectionReport { summary, models });
        }
        let model = model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .or_else(|| self.spec.suggested_models.first().copied())
            .ok_or_else(|| {
                PhoenixError::InvalidInput(
                    "Enter a model (or deployment) name first: this provider's key can only be checked by a tiny chat".into(),
                )
            })?;
        self.complete_with_tools(
            model,
            &[ChatMessage::new("user", "Reply with the single word: ok")],
            &[],
            ChatOptions {
                max_tokens: Some(8),
                temperature: None,
                ..Default::default()
            },
        )?;
        let models = self.list_models().unwrap_or_default();
        Ok(ConnectionReport {
            summary: format!(
                "Connected: {model} answered{}",
                if models.is_empty() {
                    String::new()
                } else {
                    format!(", {} model(s) listed", models.len())
                }
            ),
            models,
        })
    }

    fn check_destination(&self, request: &HttpRequest) -> Result<()> {
        use crate::providers::url_origin;
        if url_origin(&self.base_url).is_some_and(|o| Some(o) == url_origin(&request.url)) {
            return Ok(());
        }
        Err(PhoenixError::Protocol(
            "The request would leave the configured provider address".into(),
        ))
    }

    fn send(&self, request: &HttpRequest, timeout: Duration) -> Result<String> {
        self.check_destination(request)?;
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
        };
        let mut builder = http_client().request(method, &request.url).timeout(timeout);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = &request.body {
            builder = builder.body(body.to_string());
        }
        let key = self.api_key.clone();
        let (status, text) =
            block_on(async move {
                let mut response = builder.send().await.map_err(|e| network_error(&e))?;
                let status = response.status();
                let mut bytes: Vec<u8> = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|e| {
                    PhoenixError::Protocol(format!("could not read the response: {e}"))
                })? {
                    if bytes.len() + chunk.len() > MAX_BODY_BYTES {
                        return Err(PhoenixError::Protocol(
                            "the response is larger than 16 MB: refusing to read it".into(),
                        ));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok::<_, PhoenixError>((status, String::from_utf8_lossy(&bytes).into_owned()))
            })?;
        if status.is_success() {
            return Ok(text);
        }
        Err(http_error(status, &text, key.as_deref()))
    }
}

/// A server found running on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedServer {
    /// The registry row (`ollama`, `lmstudio`, `llamacpp`, `vllm`).
    pub provider_id: &'static str,
    pub name: &'static str,
    pub base_url: String,
    pub models: Vec<ModelInfo>,
}

/// Probes one local registry row at `base_url`: Ollama's native tag list first (it knows which
/// models have vision), else the OpenAI-style `/models`. Anything that does not answer with a
/// model list is not reported: a port that merely accepts connections is not a model server.
pub fn probe_local_server(spec: &'static ProviderSpec, base_url: &str) -> Option<DetectedServer> {
    let (tags_url, models_url) = wire::local_probe_urls(base_url);
    let get = |url: &str| -> Option<String> {
        let url = url.to_string();
        block_on(async move {
            let response = http_client()
                .get(&url)
                .timeout(Duration::from_millis(1500))
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            response.text().await.ok()
        })
    };
    let ollama_spec = ProviderSpec {
        models_format: providers::ModelListFormat::Ollama,
        ..*spec
    };
    let models = if spec.id == "ollama" {
        get(&tags_url).and_then(|t| parse_models_response(&ollama_spec, &t).ok())
    } else {
        None
    }
    .or_else(|| get(&models_url).and_then(|t| parse_models_response(spec, &t).ok()))?;
    Some(DetectedServer {
        provider_id: spec.id,
        name: spec.name,
        base_url: base_url.to_string(),
        models,
    })
}

/// Probes every local registry row at its default address.
pub fn detect_local_servers() -> Vec<DetectedServer> {
    providers::REGISTRY
        .iter()
        .filter(|p| p.is_local())
        .filter_map(|p| probe_local_server(p, p.base_url))
        .collect()
}

/// A transport failure in words. reqwest's `Display` includes the request URL (never a key: keys
/// ride in headers), and the cause chain is what says "connection refused".
fn network_error(error: &reqwest::Error) -> PhoenixError {
    let mut cause = String::new();
    let mut source = std::error::Error::source(error);
    while let Some(s) = source {
        cause = s.to_string();
        source = s.source();
    }
    let what = if error.is_timeout() {
        "timed out".to_string()
    } else if error.is_connect() {
        format!(
            "could not connect ({})",
            if cause.is_empty() {
                "connection refused"
            } else {
                &cause
            }
        )
    } else {
        format!(
            "request failed ({})",
            if cause.is_empty() {
                error.to_string()
            } else {
                cause
            }
        )
    };
    PhoenixError::Protocol(what)
}

/// The words of a transport failure, without the error-type prefix.
fn net_text(error: &reqwest::Error) -> String {
    match network_error(error) {
        PhoenixError::Protocol(m) => m,
        other => other.to_string(),
    }
}

/// What a 3xx answer means to the user: redirects are not followed, on purpose.
const REDIRECT_DETAIL: &str = "the address redirected the request. Suzaku does not follow redirects (that would send your key or images to another host): update the base URL to the final address";

fn http_error(status: StatusCode, body: &str, key: Option<&str>) -> PhoenixError {
    if status.is_redirection() {
        return PhoenixError::Protocol(format!(
            "the provider answered {status}: {REDIRECT_DETAIL}"
        ));
    }
    let detail = error_message(body).unwrap_or_else(|| body.trim().chars().take(300).collect());
    let detail = scrub(&detail, key);
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return PhoenixError::Unauthorized(format!("{status}: {detail}"));
    }
    PhoenixError::Protocol(format!("the provider answered {status}: {detail}"))
}

/// Removes `key` from provider text before it reaches a message the user (or a log) can see.
fn scrub(text: &str, key: Option<&str>) -> String {
    match key.filter(|k| k.len() >= 4) {
        Some(k) => text.replace(k, "[REDACTED]"),
        None => text.to_string(),
    }
}

fn new_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "suzaku-{:x}-{:x}-{:x}",
        nanos,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Re-exported so callers can name the wire types next to the client.
pub use wire::Task;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Serves `responses` to successive connections; returns the base URL and the raw requests.
    fn serve(responses: Vec<(u16, String)>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let join = thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let len = text[..split]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= split + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&buf).to_string());
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body.as_bytes()).unwrap();
            }
            seen
        });
        (format!("http://{addr}/v1"), join)
    }

    const KEY: &str = "sk-test-NOT-A-REAL-KEY";

    #[test]
    fn a_custom_endpoint_cannot_send_a_key_to_a_presets_model_list() {
        let spec = crate::providers::REGISTRY
            .iter()
            .find(|p| p.models_url.starts_with("https://"))
            .unwrap();
        let client = ProviderClient::new(spec, "https://example.test/v1", Some("test".into()));
        let request = HttpRequest {
            method: Method::Get,
            url: spec.models_url_resolved("https://example.test/v1"),
            headers: Vec::new(),
            body: None,
        };
        assert!(client.check_destination(&request).is_err());
    }

    #[test]
    fn a_chat_round_trip_sends_the_built_request() {
        let (base, server) = serve(vec![(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"hello"}}]}"#.into(),
        )]);
        let client = ProviderClient::new(providers::custom(), &base, Some(KEY.into()));
        let reply = client
            .complete_with_tools(
                "m1",
                &[ChatMessage::new("user", "hi")],
                &[],
                ChatOptions::default(),
            )
            .unwrap();
        assert_eq!(reply.content, "hello");
        let requests = server.join().unwrap();
        assert!(
            requests[0].starts_with("POST /v1/chat/completions"),
            "{}",
            requests[0]
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {KEY}").to_ascii_lowercase())
        );
        assert!(requests[0].contains(r#""model":"m1""#));
    }

    #[test]
    fn an_unauthorized_reply_is_scrubbed_of_the_key() {
        let (base, server) = serve(vec![(
            401,
            format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}"}}}}"#),
        )]);
        let client = ProviderClient::new(providers::custom(), &base, Some(KEY.into()));
        let err = client.list_models().unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, PhoenixError::Unauthorized(_)), "{err:?}");
        assert!(!err.to_string().contains(KEY), "{err}");
        assert!(err.to_string().contains("[REDACTED]"));
    }

    #[test]
    fn connection_test_lists_models_and_reports_a_count() {
        let (base, server) = serve(vec![(200, r#"{"data":[{"id":"a"},{"id":"b"}]}"#.into())]);
        let client = ProviderClient::new(providers::custom(), &base, None);
        let report = client.test_connection(None).unwrap();
        server.join().unwrap();
        assert_eq!(report.models.len(), 2);
        assert!(report.summary.contains("2 model"), "{}", report.summary);
    }

    #[test]
    fn a_provider_without_a_list_needs_a_model_for_the_chat_ping() {
        let client = ProviderClient::new(
            providers::find("azure-openai").unwrap(),
            "https://acme.openai.azure.com",
            Some(KEY.into()),
        );
        let err = client.test_connection(None).unwrap_err();
        assert!(err.to_string().contains("model"), "{err}");
    }

    #[test]
    fn a_refused_connection_is_named_in_words() {
        // Port 9 on loopback is closed.
        let client = ProviderClient::new(providers::custom(), "http://127.0.0.1:9/v1", None);
        let err = client.list_models().unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("could not connect") || text.contains("request failed"),
            "{text}"
        );
        assert!(
            !text.contains("http://127.0.0.1:9"),
            "no raw reqwest dump: {text}"
        );
    }

    #[test]
    fn images_follow_the_privacy_default() {
        let mut m = ChatMessage::new("user", "x");
        m.images.push(crate::llm::ImageContent {
            media_type: "image/png".into(),
            base64: "QQ==".into(),
        });
        let remote = ProviderClient::new(providers::find("openai").unwrap(), "", Some(KEY.into()));
        let err = remote
            .complete_with_tools("m", &[m.clone()], &[], ChatOptions::default())
            .unwrap_err();
        assert!(err.to_string().contains("send_images_allowed"), "{err}");
        // Opting in builds the request; with no server it then fails on the network, not the gate.
        let optin = ProviderClient::new(
            providers::find("openai").unwrap(),
            "http://127.0.0.1:9/v1",
            Some(KEY.into()),
        );
        let err = optin
            .complete_with_tools("m", &[m], &[], ChatOptions::default())
            .unwrap_err();
        assert!(!err.to_string().contains("send_images_allowed"), "{err}");
    }

    #[test]
    fn a_local_server_is_detected_from_its_model_list_and_a_dead_port_is_not() {
        let tags = r#"{"models":[{"name":"qwen3:8b"},{"name":"llava:7b","details":{"families":["clip"]}}]}"#;
        let (base, server) = serve(vec![(200, tags.into())]);
        let found = probe_local_server(providers::find("ollama").unwrap(), &base).unwrap();
        server.join().unwrap();
        assert_eq!(found.provider_id, "ollama");
        let ids: Vec<&str> = found.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["llava:7b", "qwen3:8b"]);
        assert_eq!(found.models[0].vision, Some(true));

        // Not Ollama's tags: falls back to the OpenAI-style list.
        let (base, server) = serve(vec![
            (404, "{}".into()),
            (200, r#"{"data":[{"id":"local-model"}]}"#.into()),
        ]);
        let found = probe_local_server(providers::find("ollama").unwrap(), &base).unwrap();
        server.join().unwrap();
        assert_eq!(found.models[0].id, "local-model");

        assert!(
            probe_local_server(
                providers::find("lmstudio").unwrap(),
                "http://127.0.0.1:9/v1"
            )
            .is_none()
        );
        let (base, server) = serve(vec![(200, "<html>not a model server</html>".into())]);
        assert!(
            probe_local_server(providers::find("lmstudio").unwrap(), &base).is_none(),
            "HTML is not a model list"
        );
        server.join().unwrap();
    }

    // ── streaming ──

    /// Serves one raw HTTP response made of `head` then `chunks` (each flushed, with a pause),
    /// then either closes or, with `hold`, waits for the client to leave.
    fn serve_raw(head: &str, chunks: Vec<Vec<u8>>, hold: bool) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let head = head.to_string();
        let join = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut buf = vec![0u8; 16384];
            let mut n = 0;
            loop {
                let k = stream.read(&mut buf[n..]).unwrap_or(0);
                n += k;
                if k == 0 || String::from_utf8_lossy(&buf[..n]).contains("\r\n\r\n") {
                    break;
                }
            }
            let _ = stream.write_all(head.as_bytes());
            for c in chunks {
                let _ = stream.write_all(&c);
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(15));
            }
            if hold {
                let mut sink = [0u8; 8];
                let _ = stream.read(&mut sink);
            }
        });
        (format!("http://{addr}/v1"), join)
    }

    const SSE_HEAD: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

    fn stream_client(base: &str) -> ProviderClient {
        ProviderClient::new(providers::custom(), base, Some(KEY.into()))
    }

    fn user_turn() -> Vec<ChatMessage> {
        vec![ChatMessage::new("user", "hi")]
    }

    #[test]
    fn a_streamed_reply_delivers_deltas_in_order_and_the_whole_message() {
        let body = include_str!("../fixtures/stream_openai_text.sse")
            .as_bytes()
            .to_vec();
        let chunks: Vec<Vec<u8>> = body.chunks(23).map(<[u8]>::to_vec).collect();
        let (base, server) = serve_raw(SSE_HEAD, chunks, false);
        let mut deltas: Vec<String> = Vec::new();
        let cancel = AtomicBool::new(false);
        let out = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &cancel,
                &mut |d| deltas.push(d.to_string()),
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(deltas.concat(), "Found 12 untagged items.");
        assert!(deltas.len() >= 3, "arrived piecewise: {deltas:?}");
        assert_eq!(out.message.content, "Found 12 untagged items.");
        assert!(!out.cancelled);
    }

    #[test]
    fn the_stream_request_asks_for_sse_and_carries_the_tools() {
        let body = include_str!("../fixtures/stream_openai_tools.sse")
            .as_bytes()
            .to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut buf = vec![0u8; 32768];
            let mut n = 0;
            loop {
                let k = stream.read(&mut buf[n..]).unwrap_or(0);
                n += k;
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if n >= split + 4 + len {
                        break;
                    }
                }
                if k == 0 {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = stream.write_all(SSE_HEAD.as_bytes());
            let _ = stream.write_all(&body);
            request
        });
        let tool = ToolDefinition {
            name: "find_untagged_items".into(),
            description: "d".into(),
            parameters: serde_json::json!({"type":"object"}),
        };
        let cancel = AtomicBool::new(false);
        let out = stream_client(&format!("http://{addr}/v1"))
            .chat_stream(
                "m",
                &user_turn(),
                &[tool],
                ChatOptions::default(),
                &cancel,
                &mut |_| {},
            )
            .unwrap();
        let request = server.join().unwrap();
        assert!(request.contains(r#""stream":true"#), "{request}");
        assert!(request.contains("find_untagged_items"));
        assert!(request.to_ascii_lowercase().contains("text/event-stream"));
        assert_eq!(out.message.tool_calls.len(), 2);
    }

    #[test]
    fn cancelling_stops_the_stream_and_keeps_the_text_so_far() {
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"Partial\"}}]}\n\n".to_vec();
        let (base, server) = serve_raw(SSE_HEAD, vec![first], true);
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let mut seen = String::new();
        let out = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &cancel,
                &mut |d| {
                    seen.push_str(d);
                    flag.store(true, Ordering::Relaxed);
                },
            )
            .unwrap();
        server.join().unwrap();
        assert!(out.cancelled);
        assert_eq!(out.message.content, "Partial");
        assert_eq!(seen, "Partial");
    }

    #[test]
    fn a_provider_that_ignores_stream_still_answers() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"Plain answer"}}]}"#;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let (base, server) = serve_raw(&head, vec![body.as_bytes().to_vec()], false);
        let mut got = String::new();
        let out = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |d| got.push_str(d),
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(
            (got.as_str(), out.message.content.as_str()),
            ("Plain answer", "Plain answer")
        );
    }

    fn http_failure(status: u16, extra_header: &str, body: &str) -> ChatError {
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{extra_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let (base, server) = serve_raw(&head, vec![body.as_bytes().to_vec()], false);
        let err = stream_client(&base)
            .chat_stream(
                "gpt-x",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        server.join().unwrap();
        err
    }

    #[test]
    fn failures_are_classified_and_explained() {
        let bad = http_failure(
            401,
            "",
            &format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}"}}}}"#),
        );
        assert_eq!(bad.kind, ChatErrorKind::BadKey);
        assert!(!bad.detail.contains(KEY) && !bad.user_message("OpenAI", "gpt-x").contains(KEY));
        assert!(
            bad.user_message("OpenAI", "gpt-x")
                .contains("did not accept the API key")
        );

        let limited = http_failure(
            429,
            "Retry-After: 17\r\n",
            r#"{"error":{"message":"Rate limit reached"}}"#,
        );
        assert_eq!(
            (limited.kind, limited.retry_after),
            (ChatErrorKind::RateLimit, Some(17))
        );
        assert!(
            limited
                .user_message("OpenAI", "gpt-x")
                .contains("about 17 s")
        );

        let missing = http_failure(
            404,
            "",
            r#"{"error":{"message":"The model `gpt-x` does not exist"}}"#,
        );
        assert_eq!(missing.kind, ChatErrorKind::ModelMissing);
        assert!(missing.user_message("OpenAI", "gpt-x").contains("“gpt-x”"));
        let missing400 = http_failure(
            400,
            "",
            r#"{"error":{"message":"Invalid model: gpt-x is not available"}}"#,
        );
        assert_eq!(missing400.kind, ChatErrorKind::ModelMissing);

        let tools = http_failure(
            400,
            "",
            r#"{"error":{"message":"this model does not support tools"}}"#,
        );
        assert_eq!(tools.kind, ChatErrorKind::ToolsUnsupported);

        assert_eq!(
            http_failure(503, "", r#"{"error":{"message":"overloaded"}}"#).kind,
            ChatErrorKind::Server
        );
        assert_eq!(http_failure(418, "", "teapot").kind, ChatErrorKind::Other);
    }

    #[test]
    fn network_and_refusal_errors_have_their_own_kinds() {
        let err = stream_client("http://127.0.0.1:9/v1")
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(err.kind, ChatErrorKind::Network, "{err}");
        assert!(
            err.user_message("Ollama", "m")
                .contains("Could not reach Ollama")
        );
        let mut m = ChatMessage::new("user", "x");
        m.images.push(crate::llm::ImageContent {
            media_type: "image/png".into(),
            base64: "QQ==".into(),
        });
        let remote = ProviderClient::new(providers::find("openai").unwrap(), "", Some(KEY.into()));
        let refused = remote
            .chat_stream(
                "m",
                &[m],
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(refused.kind, ChatErrorKind::Refused);
        let no_key = ProviderClient::new(providers::find("openai").unwrap(), "", None)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(no_key.kind, ChatErrorKind::Refused);
    }

    #[test]
    fn an_in_stream_error_event_fails_the_turn() {
        let ev = b"data: {\"error\":{\"message\":\"The server is overloaded\"}}\n\n".to_vec();
        let (base, server) = serve_raw(SSE_HEAD, vec![ev], false);
        let err = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        server.join().unwrap();
        assert!(err.detail.contains("overloaded"), "{err}");
    }

    #[test]
    fn redirects_are_not_followed_so_keys_and_images_stay_with_the_chosen_host() {
        // Host B must never see a request: A answers 307 pointing at it.
        let b = TcpListener::bind("127.0.0.1:0").unwrap();
        b.set_nonblocking(true).unwrap();
        let b_addr = b.local_addr().unwrap();
        let head = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{b_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let (base, server) = serve_raw(&head, vec![], false);
        let err = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        server.join().unwrap();
        assert!(err.detail.contains("does not follow redirects"), "{err}");
        assert!(
            b.accept().is_err(),
            "the redirect target was never contacted"
        );
        // The same holds for the non-streaming calls (model list, tests).
        let (base, server) = serve_raw(&head, vec![], false);
        let err = stream_client(&base).list_models().unwrap_err();
        server.join().unwrap();
        assert!(
            err.to_string().contains("does not follow redirects"),
            "{err}"
        );
        assert!(b.accept().is_err());
    }

    #[test]
    fn an_oversized_response_is_refused_not_buffered() {
        let big = vec![b'x'; MAX_BODY_BYTES + 1024];
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            big.len()
        );
        let chunks: Vec<Vec<u8>> = big.chunks(1 << 20).map(<[u8]>::to_vec).collect();
        let (base, server) = serve_raw(&head, chunks, false);
        let err = stream_client(&base).list_models().unwrap_err();
        let _ = server.join();
        assert!(err.to_string().contains("larger than 16 MB"), "{err}");
        // Same for a non-SSE chat body and for an endless event stream.
        let (base, server) = serve_raw(
            &head,
            big.chunks(1 << 20).map(<[u8]>::to_vec).collect(),
            false,
        );
        let err = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        let _ = server.join();
        assert!(err.detail.contains("larger than 16 MB"), "{err}");
        let filler = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
            "y".repeat(1 << 20)
        )
        .into_bytes();
        let (base, server) = serve_raw(SSE_HEAD, vec![filler; 18], false);
        let err = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        let _ = server.join();
        assert!(err.detail.contains("larger than 16 MB"), "{err}");
    }

    #[test]
    fn an_error_event_at_the_end_of_a_stream_is_scrubbed_of_the_key() {
        // No trailing blank line: the error event is only seen by `finish`.
        let ev = format!("data: {{\"error\":{{\"message\":\"bad key {KEY}\"}}}}").into_bytes();
        let (base, server) = serve_raw(SSE_HEAD, vec![ev], false);
        let err = stream_client(&base)
            .chat_stream(
                "m",
                &user_turn(),
                &[],
                ChatOptions::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        server.join().unwrap();
        assert!(
            !err.detail.contains(KEY) && err.detail.contains("[REDACTED]"),
            "{err}"
        );
    }

    #[test]
    fn debug_does_not_show_the_key() {
        let client =
            ProviderClient::new(providers::custom(), "https://x.test/v1", Some(KEY.into()));
        assert!(!format!("{client:?}").contains(KEY));
    }
}
