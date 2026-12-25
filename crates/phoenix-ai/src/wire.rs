//! Request building and response parsing per API family. Pure functions over JSON: nothing here
//! opens a socket, so every family is tested against recorded fixtures with no live call.
//!
//! The privacy gate lives in one place, [`check_images`], and every chat builder calls it first:
//! an image-bearing message is refused unless the caller says images may go to this endpoint
//! (the user chose this account for the vision task, or it runs on this machine). A key only
//! ever travels in a header, never in a URL, and request/response debug output masks it.

use std::fmt;

use phoenix_core::{PhoenixError, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::llm::{ChatMessage, ToolCall, ToolDefinition};
use crate::providers::{ApiFamily, AuthStyle, HeaderValue, ModelListFormat, ProviderSpec};

/// The Azure OpenAI API version the builders use (documented stable release).
pub const AZURE_API_VERSION: &str = "2024-10-21";
/// Anthropic's required `anthropic-version` header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Anthropic requires `max_tokens`; used when the caller sets none.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// A built request, ready for any HTTP client. `Debug` masks credential headers.
#[derive(Clone, PartialEq)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Value>,
}

impl HttpRequest {
    /// The value of header `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn is_credential_header(name: &str) -> bool {
    ["authorization", "x-api-key", "api-key", "x-goog-api-key"]
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h))
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str(),
                    if is_credential_header(k) {
                        "[REDACTED]"
                    } else {
                        v.as_str()
                    },
                )
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("has_body", &self.body.is_some())
            .finish()
    }
}

/// Where one request goes: a registry row, the account's base URL, its key and session id.
#[derive(Clone, Copy)]
pub struct Endpoint<'a> {
    pub spec: &'a ProviderSpec,
    pub base_url: &'a str,
    pub api_key: Option<&'a str>,
    /// A stable id for this client, sent where a provider asks for one.
    pub session_id: Option<&'a str>,
}

impl fmt::Debug for Endpoint<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("spec", &self.spec.id)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Optional chat parameters.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ChatOptions {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// Ask for a server-sent-events reply (`stream: true`); see [`crate::stream`].
    pub stream: bool,
}

fn join_url(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

fn check_endpoint(ep: &Endpoint<'_>) -> Result<()> {
    let base = ep.base_url.trim();
    if base.contains('{') || base.contains('}') {
        return Err(PhoenixError::InvalidInput(format!(
            "{}: fill in the placeholder in the base URL ({base})",
            ep.spec.name
        )));
    }
    if !(base.starts_with("https://") || base.starts_with("http://")) {
        return Err(PhoenixError::InvalidInput(format!(
            "{}: the base URL must start with http:// or https://",
            ep.spec.name
        )));
    }
    if ep.spec.needs_key && ep.api_key.is_none_or(|k| k.trim().is_empty()) {
        return Err(PhoenixError::InvalidInput(format!(
            "{} needs an API key",
            ep.spec.name
        )));
    }
    Ok(())
}

fn auth_header(style: AuthStyle, key: Option<&str>) -> Option<(String, String)> {
    let key = key.map(str::trim).filter(|k| !k.is_empty())?;
    match style {
        AuthStyle::None => None,
        AuthStyle::Bearer => Some(("authorization".into(), format!("Bearer {key}"))),
        AuthStyle::XApiKey => Some(("x-api-key".into(), key.to_string())),
        AuthStyle::ApiKeyHeader => Some(("api-key".into(), key.to_string())),
        AuthStyle::GoogleApiKey => Some(("x-goog-api-key".into(), key.to_string())),
    }
}

fn base_headers(
    ep: &Endpoint<'_>,
    style: AuthStyle,
    family: ApiFamily,
    json_body: bool,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    headers.push((
        "user-agent".into(),
        format!("Suzaku/{}", env!("CARGO_PKG_VERSION")),
    ));
    headers.push(("accept".into(), "application/json".into()));
    if json_body {
        headers.push(("content-type".into(), "application/json".into()));
    }
    if family == ApiFamily::Anthropic {
        headers.push(("anthropic-version".into(), ANTHROPIC_VERSION.into()));
    }
    headers.extend(auth_header(style, ep.api_key));
    for (name, value) in ep.spec.extra_headers {
        match value {
            HeaderValue::Static(v) => headers.push(((*name).into(), (*v).into())),
            HeaderValue::SessionId => {
                if let Some(id) = ep.session_id {
                    headers.push(((*name).into(), id.to_string()));
                }
            }
        }
    }
    headers
}

// ── Privacy gate ─────────────────────────────────────────────────────────────────────────

/// Refuses image-bearing messages unless `images_allowed`. Runs ahead of every family's builder
/// so no dialect can forget it (D26: only ids, metadata and text go remote by default).
pub fn check_images(messages: &[ChatMessage], images_allowed: bool) -> Result<()> {
    if !images_allowed && messages.iter().any(|m| !m.images.is_empty()) {
        return Err(PhoenixError::InvalidInput(
            "image content requires send_images_allowed (D26: only ids, metadata and text go remote by default)".into(),
        ));
    }
    Ok(())
}

// ── Chat requests ────────────────────────────────────────────────────────────────────────

/// Builds the chat request for `ep`'s family.
pub fn build_chat_request(
    ep: &Endpoint<'_>,
    model: &str,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    options: ChatOptions,
    images_allowed: bool,
) -> Result<HttpRequest> {
    check_images(messages, images_allowed)?;
    check_endpoint(ep)?;
    if model.trim().is_empty() {
        return Err(PhoenixError::InvalidInput("choose a model first".into()));
    }
    match ep.spec.family {
        ApiFamily::OpenAiCompat => {
            let mut body = json!({
                "model": model,
                "messages": openai_messages(messages)?,
            });
            insert_openai_options(&mut body, ep.spec.id == "openai", tools, options)?;
            Ok(HttpRequest {
                method: Method::Post,
                url: join_url(ep.base_url, ep.spec.chat_path),
                headers: base_headers(ep, ep.spec.auth, ApiFamily::OpenAiCompat, true),
                body: Some(body),
            })
        }
        ApiFamily::AzureOpenAi => {
            // The deployment named in the URL picks the model; the body has no "model".
            let mut body = json!({ "messages": openai_messages(messages)? });
            insert_openai_options(&mut body, true, tools, options)?;
            Ok(HttpRequest {
                method: Method::Post,
                url: format!(
                    "{}/openai/deployments/{}/chat/completions?api-version={AZURE_API_VERSION}",
                    ep.base_url.trim_end_matches('/'),
                    percent_encode_segment(model.trim())
                ),
                headers: base_headers(ep, ep.spec.auth, ApiFamily::AzureOpenAi, true),
                body: Some(body),
            })
        }
        ApiFamily::Anthropic => Ok(HttpRequest {
            method: Method::Post,
            url: join_url(ep.base_url, ep.spec.chat_path),
            headers: base_headers(ep, ep.spec.auth, ApiFamily::Anthropic, true),
            body: Some(anthropic_body(model, messages, tools, options)?),
        }),
    }
}

/// OpenAI's newer models reject `max_tokens` in favour of `max_completion_tokens`; Azure
/// accepts the same. Other OpenAI-compatible servers still expect `max_tokens`.
fn insert_openai_options(
    body: &mut Value,
    completion_tokens_name: bool,
    tools: &[ToolDefinition],
    options: ChatOptions,
) -> Result<()> {
    if !tools.is_empty() {
        body["tools"] = serde_json::to_value(tools)
            .map_err(|e| PhoenixError::Protocol(format!("tool serialization failed: {e}")))?;
    }
    if let Some(max) = options.max_tokens {
        let key = if completion_tokens_name {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[key] = json!(max);
    }
    if let Some(t) = options.temperature {
        body["temperature"] = json!(t);
    }
    if options.stream {
        body["stream"] = json!(true);
    }
    Ok(())
}

/// One OpenAI-shaped message. Images become `image_url` data parts.
pub fn openai_message_json(message: &ChatMessage) -> Result<Value> {
    let content = if message.images.is_empty() {
        json!(message.content)
    } else {
        let mut parts = vec![json!({ "type": "text", "text": message.content })];
        for image in &message.images {
            parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{};base64,{}", image.media_type, image.base64) }
            }));
        }
        json!(parts)
    };
    let mut value = json!({ "role": message.role, "content": content });
    if let Some(id) = &message.tool_call_id {
        value["tool_call_id"] = json!(id);
    }
    if !message.tool_calls.is_empty() {
        value["tool_calls"] = serde_json::to_value(&message.tool_calls)
            .map_err(|e| PhoenixError::Protocol(format!("tool call serialization failed: {e}")))?;
    }
    Ok(value)
}

fn openai_messages(messages: &[ChatMessage]) -> Result<Vec<Value>> {
    messages.iter().map(openai_message_json).collect()
}

/// Anthropic Messages body: system text is lifted out, tool results ride in user turns.
fn anthropic_body(
    model: &str,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    options: ChatOptions,
) -> Result<Value> {
    let mut system: Vec<&str> = Vec::new();
    let mut turns: Vec<Value> = Vec::new();
    for m in messages {
        match m.role.as_str() {
            "system" => {
                if !m.content.trim().is_empty() {
                    system.push(m.content.as_str());
                }
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                if !m.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": m.content }));
                }
                for call in &m.tool_calls {
                    let input = match &call.arguments {
                        Value::Object(_) => call.arguments.clone(),
                        Value::String(raw) => serde_json::from_str::<Value>(raw)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({})),
                        _ => json!({}),
                    };
                    blocks.push(json!({
                        "type": "tool_use", "id": call.id, "name": call.name, "input": input
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "" }));
                }
                turns.push(json!({ "role": "assistant", "content": blocks }));
            }
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": m.content,
                });
                // Consecutive results answer one assistant turn: they share one user message.
                match turns.last_mut() {
                    Some(last)
                        if last["role"] == "user"
                            && last["content"]
                                .as_array()
                                .is_some_and(|c| c.iter().all(|b| b["type"] == "tool_result")) =>
                    {
                        if let Some(content) = last["content"].as_array_mut() {
                            content.push(block);
                        }
                    }
                    _ => turns.push(json!({ "role": "user", "content": [block] })),
                }
            }
            _ => {
                if m.images.is_empty() {
                    turns.push(json!({ "role": "user", "content": m.content }));
                } else {
                    let mut blocks: Vec<Value> = m
                        .images
                        .iter()
                        .map(|i| {
                            json!({
                                "type": "image",
                                "source": { "type": "base64", "media_type": i.media_type, "data": i.base64 }
                            })
                        })
                        .collect();
                    blocks.push(json!({ "type": "text", "text": m.content }));
                    turns.push(json!({ "role": "user", "content": blocks }));
                }
            }
        }
    }
    let mut body = json!({
        "model": model,
        "max_tokens": options.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "messages": turns,
    });
    if !system.is_empty() {
        body["system"] = json!(system.join("\n\n"));
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters,
                    })
                })
                .collect(),
        );
    }
    if let Some(t) = options.temperature {
        body["temperature"] = json!(t);
    }
    if options.stream {
        body["stream"] = json!(true);
    }
    Ok(body)
}

/// Percent-encodes one URL path segment (a deployment name).
fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::new();
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ── Chat responses ───────────────────────────────────────────────────────────────────────

/// Parses a successful chat response body.
pub fn parse_chat_response(family: ApiFamily, text: &str) -> Result<ChatMessage> {
    match family {
        ApiFamily::OpenAiCompat | ApiFamily::AzureOpenAi => parse_openai_chat(text),
        ApiFamily::Anthropic => parse_anthropic_chat(text),
    }
}

#[derive(Deserialize)]
struct OpenAiResponse {
    choices: Vec<OpenAiChoice>,
}
#[derive(Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
}
#[derive(Deserialize)]
struct OpenAiMessage {
    #[serde(default)]
    role: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OpenAiToolCall>,
}
#[derive(Deserialize)]
struct OpenAiToolCall {
    id: String,
    function: OpenAiFunction,
}
#[derive(Deserialize)]
struct OpenAiFunction {
    name: String,
    #[serde(default)]
    arguments: String,
}

/// An OpenAI-shaped chat completion.
pub fn parse_openai_chat(text: &str) -> Result<ChatMessage> {
    let parsed: OpenAiResponse = serde_json::from_str(text)
        .map_err(|e| PhoenixError::Protocol(format!("llm returned malformed JSON: {e}")))?;
    let message = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| PhoenixError::Protocol("llm returned no choices".into()))?
        .message;
    let tool_calls = message
        .tool_calls
        .into_iter()
        .map(|call| ToolCall {
            id: call.id,
            name: call.function.name,
            arguments: match serde_json::from_str(&call.function.arguments) {
                Ok(parsed) => parsed,
                Err(_) => Value::String(call.function.arguments),
            },
        })
        .collect();
    Ok(ChatMessage {
        role: if message.role.is_empty() {
            "assistant".into()
        } else {
            message.role
        },
        content: message.content.unwrap_or_default(),
        images: Vec::new(),
        tool_call_id: None,
        tool_calls,
    })
}

fn parse_anthropic_chat(text: &str) -> Result<ChatMessage> {
    let value: Value = serde_json::from_str(text)
        .map_err(|e| PhoenixError::Protocol(format!("llm returned malformed JSON: {e}")))?;
    let blocks = value["content"]
        .as_array()
        .ok_or_else(|| PhoenixError::Protocol("llm returned no content".into()))?;
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => content.push_str(block["text"].as_str().unwrap_or_default()),
            Some("tool_use") => tool_calls.push(ToolCall {
                id: block["id"].as_str().unwrap_or_default().to_string(),
                name: block["name"].as_str().unwrap_or_default().to_string(),
                arguments: block["input"].clone(),
            }),
            _ => {}
        }
    }
    Ok(ChatMessage {
        role: "assistant".into(),
        content,
        images: Vec::new(),
        tool_call_id: None,
        tool_calls,
    })
}

/// The human message inside a provider's error body (`error.message`, `error` as a string,
/// or `message`), or `None` when the body is not JSON.
pub fn error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let msg = value["error"]["message"]
        .as_str()
        .or_else(|| value["error"].as_str())
        .or_else(|| value["message"].as_str())
        .or_else(|| value["detail"].as_str())?;
    Some(msg.to_string())
}

// ── Embeddings ───────────────────────────────────────────────────────────────────────────

/// Builds an embeddings request (OpenAI-compatible and Azure only).
pub fn build_embeddings_request(
    ep: &Endpoint<'_>,
    model: &str,
    inputs: &[String],
) -> Result<HttpRequest> {
    check_endpoint(ep)?;
    if model.trim().is_empty() {
        return Err(PhoenixError::InvalidInput(
            "choose an embedding model first".into(),
        ));
    }
    if ep.spec.embeddings_path.is_empty() {
        return Err(PhoenixError::Unsupported(format!(
            "{} has no embeddings endpoint",
            ep.spec.name
        )));
    }
    match ep.spec.family {
        ApiFamily::OpenAiCompat => Ok(HttpRequest {
            method: Method::Post,
            url: join_url(ep.base_url, ep.spec.embeddings_path),
            headers: base_headers(ep, ep.spec.auth, ApiFamily::OpenAiCompat, true),
            body: Some(json!({ "model": model, "input": inputs })),
        }),
        ApiFamily::AzureOpenAi => Ok(HttpRequest {
            method: Method::Post,
            url: format!(
                "{}/openai/deployments/{}/embeddings?api-version={AZURE_API_VERSION}",
                ep.base_url.trim_end_matches('/'),
                percent_encode_segment(model.trim())
            ),
            headers: base_headers(ep, ep.spec.auth, ApiFamily::AzureOpenAi, true),
            body: Some(json!({ "input": inputs })),
        }),
        ApiFamily::Anthropic => Err(PhoenixError::Unsupported(
            "Anthropic has no embeddings endpoint".into(),
        )),
    }
}

/// The vectors of an embeddings response, in input order.
pub fn parse_embeddings_response(text: &str) -> Result<Vec<Vec<f32>>> {
    let value: Value = serde_json::from_str(text)
        .map_err(|e| PhoenixError::Protocol(format!("embeddings response is not JSON: {e}")))?;
    let data = value["data"]
        .as_array()
        .ok_or_else(|| PhoenixError::Protocol("embeddings response has no data".into()))?;
    let mut rows: Vec<(u64, Vec<f32>)> = Vec::with_capacity(data.len());
    for (position, entry) in data.iter().enumerate() {
        let vector = entry["embedding"]
            .as_array()
            .ok_or_else(|| PhoenixError::Protocol("an embedding is not a list of numbers".into()))?
            .iter()
            .map(|n| {
                n.as_f64()
                    .map(|f| f as f32)
                    .ok_or_else(|| PhoenixError::Protocol("an embedding holds a non-number".into()))
            })
            .collect::<Result<Vec<f32>>>()?;
        rows.push((entry["index"].as_u64().unwrap_or(position as u64), vector));
    }
    rows.sort_by_key(|(index, _)| *index);
    Ok(rows.into_iter().map(|(_, v)| v).collect())
}

// ── Model lists ──────────────────────────────────────────────────────────────────────────

/// What a model is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    Chat,
    Embedding,
    /// Speech, image, moderation and other models the app does not use.
    Other,
}

/// A task a model can be picked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Task {
    Chat,
    Vision,
    Embeddings,
}

/// One entry of a provider's model list. Fields are `None` when the provider's list did not
/// say (most lists carry no capability data); [`classify_model_id`] fills in what a name implies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub name: Option<String>,
    pub kind: ModelKind,
    pub vision: Option<bool>,
    pub tools: Option<bool>,
    pub context: Option<u64>,
}

impl ModelInfo {
    /// Whether the model can be offered for `task`. An unknown vision ability is offered, not
    /// hidden: a model list that says nothing is not a "no".
    pub fn fits(&self, task: Task) -> bool {
        match task {
            Task::Chat => self.kind == ModelKind::Chat,
            Task::Vision => self.kind == ModelKind::Chat && self.vision != Some(false),
            Task::Embeddings => self.kind == ModelKind::Embedding,
        }
    }
}

/// Builds the model-list request, `None` when the provider offers no list.
pub fn build_models_request(ep: &Endpoint<'_>) -> Result<Option<HttpRequest>> {
    if !ep.spec.lists_models() {
        return Ok(None);
    }
    check_endpoint(ep)?;
    let url = ep.spec.models_url_resolved(ep.base_url);
    let style = ep.spec.models_auth.unwrap_or(ep.spec.auth);
    Ok(Some(HttpRequest {
        method: Method::Get,
        url,
        headers: base_headers(ep, style, ep.spec.family, false),
        body: None,
    }))
}

/// Builds the cheapest authenticated call that proves the key: a key-check endpoint, a
/// non-public model list, or `None` when only a chat ping can (the caller then pings with a
/// fixed one-word prompt, never library content).
pub fn build_key_check_request(ep: &Endpoint<'_>) -> Result<Option<HttpRequest>> {
    if !ep.spec.check_path.is_empty() {
        check_endpoint(ep)?;
        return Ok(Some(HttpRequest {
            method: Method::Get,
            url: join_url(ep.base_url, ep.spec.check_path),
            headers: base_headers(ep, ep.spec.auth, ep.spec.family, false),
            body: None,
        }));
    }
    if ep.spec.models_public && ep.spec.needs_key {
        return Ok(None);
    }
    build_models_request(ep)
}

/// Parses a model-list response per the provider's format. Entries the app cannot call
/// through the account's dialect are dropped (OpenCode lists every endpoint's models).
pub fn parse_models_response(spec: &ProviderSpec, text: &str) -> Result<Vec<ModelInfo>> {
    let value: Value = serde_json::from_str(text)
        .map_err(|e| PhoenixError::Protocol(format!("model list is not JSON: {e}")))?;
    let mut models = match spec.models_format {
        ModelListFormat::None => Vec::new(),
        ModelListFormat::OpenAi => parse_openai_models(&value),
        ModelListFormat::OpenCode => parse_opencode_models(spec, &value),
        ModelListFormat::Gemini => parse_gemini_models(&value),
        ModelListFormat::Anthropic => parse_anthropic_models(&value),
        ModelListFormat::Ollama => parse_ollama_models(&value),
    };
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    Ok(models)
}

fn entries<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key]
        .as_array()
        .or_else(|| value.as_array())
        .map_or(&[], Vec::as_slice)
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_openai_models(value: &Value) -> Vec<ModelInfo> {
    entries(value, "data")
        .iter()
        .filter_map(|m| {
            let id = str_field(m, "id")?;
            let (mut kind, mut vision) = classify_model_id(&id);
            let mut tools = None;
            // OpenRouter (and some gateways) describe each model's modalities and parameters.
            if let Some(inputs) = m["architecture"]["input_modalities"].as_array() {
                vision = Some(inputs.iter().any(|i| i.as_str() == Some("image")));
            }
            if let Some(outputs) = m["architecture"]["output_modalities"].as_array()
                && !outputs.iter().any(|o| o.as_str() == Some("text"))
                && kind == ModelKind::Chat
            {
                kind = ModelKind::Other;
            }
            if let Some(params) = m["supported_parameters"].as_array() {
                tools = Some(params.iter().any(|p| p.as_str() == Some("tools")));
            }
            Some(ModelInfo {
                name: str_field(m, "name"),
                context: m["context_length"].as_u64(),
                id,
                kind,
                vision,
                tools,
            })
        })
        .collect()
}

fn parse_opencode_models(spec: &ProviderSpec, value: &Value) -> Vec<ModelInfo> {
    entries(value, "data")
        .iter()
        .filter_map(|m| {
            let id = str_field(m, "id")?;
            let has_api = |name: &str| m["api"].get(name).is_some();
            let kind = match m["type"].as_str()? {
                "chat" if has_api(spec.models_require_api) => ModelKind::Chat,
                "embedding" if spec.caps.embeddings && has_api("embeddings") => {
                    ModelKind::Embedding
                }
                // Chat models on another API (Responses, Messages, generate-content), and every
                // non-text model: not callable through this account.
                _ => return None,
            };
            let vision = m["modalities"]["input"].as_array().map(|inputs| {
                inputs
                    .iter()
                    .any(|i| i.as_str().is_some_and(|s| s.starts_with("image/")))
            });
            Some(ModelInfo {
                name: str_field(m, "name"),
                context: m["limit"]["context"].as_u64(),
                tools: m["capabilities"]["tools"]["supported"].as_bool(),
                id,
                kind,
                vision,
            })
        })
        .collect()
}

fn parse_gemini_models(value: &Value) -> Vec<ModelInfo> {
    entries(value, "models")
        .iter()
        .filter_map(|m| {
            let full = str_field(m, "name")?;
            let id = full.strip_prefix("models/").unwrap_or(&full).to_string();
            let methods: Vec<&str> = m["supportedGenerationMethods"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let kind = if methods.contains(&"generateContent") {
                ModelKind::Chat
            } else if methods
                .iter()
                .any(|x| x.contains("embed") || x.contains("Embed"))
            {
                ModelKind::Embedding
            } else {
                return None;
            };
            let gemini = id.starts_with("gemini");
            Some(ModelInfo {
                name: str_field(m, "displayName"),
                context: m["inputTokenLimit"].as_u64(),
                kind,
                vision: (kind == ModelKind::Chat && gemini).then_some(true),
                tools: (kind == ModelKind::Chat && gemini).then_some(true),
                id,
            })
        })
        .collect()
}

fn parse_anthropic_models(value: &Value) -> Vec<ModelInfo> {
    entries(value, "data")
        .iter()
        .filter_map(|m| {
            Some(ModelInfo {
                id: str_field(m, "id")?,
                name: str_field(m, "display_name"),
                kind: ModelKind::Chat,
                vision: Some(true),
                tools: Some(true),
                context: None,
            })
        })
        .collect()
}

fn parse_ollama_models(value: &Value) -> Vec<ModelInfo> {
    entries(value, "models")
        .iter()
        .filter_map(|m| {
            let id = str_field(m, "name").or_else(|| str_field(m, "model"))?;
            let (kind, mut vision) = classify_model_id(&id);
            if m["details"]["families"]
                .as_array()
                .is_some_and(|f| f.iter().any(|x| x.as_str() == Some("clip")))
            {
                vision = Some(true);
            }
            Some(ModelInfo {
                id,
                name: None,
                kind,
                vision,
                tools: None,
                context: None,
            })
        })
        .collect()
}

/// What a model id implies about its kind and vision ability. Only confident name patterns
/// answer; anything else is a chat model of unknown vision ability. This is a heuristic for
/// lists that carry no capability data, not a promise.
pub fn classify_model_id(id: &str) -> (ModelKind, Option<bool>) {
    let id = id.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| id.contains(n));
    if has(&[
        "embed",
        "bge-",
        "/bge",
        "e5-",
        "gte-",
        "minilm",
        "nomic-",
        "snowflake-arctic-embed",
        "text-embedding",
    ]) {
        return (ModelKind::Embedding, None);
    }
    if has(&[
        "whisper",
        "tts",
        "dall-e",
        "gpt-image",
        "imagen",
        "moderation",
        "rerank",
        "transcribe",
        "speech",
        "realtime",
        "stable-diffusion",
        "flux",
    ]) {
        return (ModelKind::Other, None);
    }
    let vision = has(&[
        "vision",
        "-vl",
        "vl-",
        "llava",
        "pixtral",
        "gpt-4o",
        "gpt-4.1",
        "gpt-5",
        "gemini",
        "claude",
        "gemma-3",
        "gemma3",
        "llama-4",
        "llama3.2-vision",
        "minicpm-v",
        "moondream",
        "grok-4",
        "qwen3.5",
        "qwen3.6",
        "qwen3.8",
        "omni",
    ]);
    (ModelKind::Chat, vision.then_some(true))
}

/// The registry-independent pieces of a local server's model list, for detection: the native
/// Ollama tags endpoint on the server root, and the OpenAI-style list as a fallback.
pub fn local_probe_urls(base_url: &str) -> (String, String) {
    let root = base_url.trim_end_matches('/');
    let root = root.strip_suffix("/v1").unwrap_or(root);
    (format!("{root}/api/tags"), format!("{root}/v1/models"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ImageContent;
    use crate::providers::{self, REGISTRY};

    const OPENCODE_MODELS: &str = include_str!("../fixtures/opencode_models.json");
    const OPENROUTER_MODELS: &str = include_str!("../fixtures/openrouter_models.json");

    const KEY: &str = "sk-test-NOT-A-REAL-KEY";

    fn ep<'a>(id: &str, base: &'a str, key: Option<&'a str>) -> Endpoint<'a> {
        Endpoint {
            spec: providers::find(id).unwrap(),
            base_url: base,
            api_key: key,
            session_id: Some("sess-1"),
        }
    }

    fn spec_ep(id: &str, key: Option<&'static str>) -> Endpoint<'static> {
        let spec = providers::find(id).unwrap();
        let base = if spec.base_url.contains("{resource}") {
            "https://acme.openai.azure.com"
        } else if spec.base_url.contains("{region}") {
            "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1"
        } else {
            spec.base_url
        };
        Endpoint {
            spec,
            base_url: base,
            api_key: key,
            session_id: Some("sess-1"),
        }
    }

    fn user(text: &str) -> ChatMessage {
        ChatMessage::new("user", text)
    }

    fn with_image(text: &str) -> ChatMessage {
        let mut m = ChatMessage::new("user", text);
        m.images.push(ImageContent {
            media_type: "image/jpeg".into(),
            base64: "QUJD".into(),
        });
        m
    }

    fn tool() -> ToolDefinition {
        ToolDefinition {
            name: "search".into(),
            description: "Search the library".into(),
            parameters: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
        }
    }

    // ── OpenAI-compatible ──

    #[test]
    fn openai_compatible_chat_request_shape() {
        let req = build_chat_request(
            &spec_ep("deepseek", Some(KEY)),
            "deepseek-chat",
            &[ChatMessage::new("system", "be brief"), user("hi")],
            &[tool()],
            ChatOptions {
                max_tokens: Some(64),
                temperature: Some(0.2),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(req.method, Method::Post);
        assert_eq!(req.url, "https://api.deepseek.com/chat/completions");
        assert_eq!(req.header("authorization"), Some(&*format!("Bearer {KEY}")));
        assert_eq!(req.header("content-type"), Some("application/json"));
        let body = req.body.unwrap();
        assert_eq!(body["model"], "deepseek-chat");
        assert_eq!(body["max_tokens"], 64);
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(
            body["messages"][0],
            json!({"role":"system","content":"be brief"})
        );
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "search");
    }

    #[test]
    fn openai_itself_uses_max_completion_tokens() {
        let req = build_chat_request(
            &spec_ep("openai", Some(KEY)),
            "gpt-4o-mini",
            &[user("hi")],
            &[],
            ChatOptions {
                max_tokens: Some(8),
                temperature: None,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let body = req.body.unwrap();
        assert_eq!(body["max_completion_tokens"], 8);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn every_openai_compatible_row_builds_a_chat_url_under_its_base() {
        for p in REGISTRY
            .iter()
            .filter(|p| p.family == ApiFamily::OpenAiCompat)
        {
            let e = spec_ep(p.id, Some(KEY));
            let base = if p.id == "custom" {
                "https://llm.example.test/v1"
            } else {
                e.base_url
            };
            let e = Endpoint {
                base_url: base,
                ..e
            };
            let req = build_chat_request(&e, "m", &[user("x")], &[], ChatOptions::default(), false)
                .unwrap();
            assert_eq!(
                req.url,
                format!("{}{}", base.trim_end_matches('/'), p.chat_path),
                "{}",
                p.id
            );
            assert!(req.url.starts_with("http"), "{}", p.id);
            assert!(
                !req.url.contains(KEY),
                "{}: key must never be in the URL",
                p.id
            );
            assert_eq!(req.body.as_ref().unwrap()["model"], "m");
        }
    }

    #[test]
    fn auth_header_style_follows_the_registry() {
        let h = |id: &str, name: &str| {
            build_chat_request(
                &spec_ep(id, Some(KEY)),
                "m",
                &[user("x")],
                &[],
                ChatOptions::default(),
                false,
            )
            .unwrap()
            .header(name)
            .map(str::to_string)
        };
        assert_eq!(
            h("openai", "authorization").as_deref(),
            Some(&*format!("Bearer {KEY}"))
        );
        assert_eq!(h("anthropic", "x-api-key").as_deref(), Some(KEY));
        assert_eq!(h("anthropic", "authorization"), None);
        assert_eq!(h("azure-openai", "api-key").as_deref(), Some(KEY));
        assert_eq!(h("azure-openai", "authorization"), None);
        assert_eq!(
            h("bedrock", "authorization").as_deref(),
            Some(&*format!("Bearer {KEY}"))
        );
        assert_eq!(
            h("ollama", "authorization"),
            None,
            "a keyless server gets no auth header"
        );
    }

    #[test]
    fn a_key_is_required_where_the_provider_needs_one_and_never_otherwise() {
        let none = build_chat_request(
            &spec_ep("openai", None),
            "m",
            &[user("x")],
            &[],
            ChatOptions::default(),
            false,
        );
        assert!(matches!(none, Err(PhoenixError::InvalidInput(m)) if m.contains("API key")));
        let blank = build_chat_request(
            &spec_ep("openai", Some("  ")),
            "m",
            &[user("x")],
            &[],
            ChatOptions::default(),
            false,
        );
        assert!(blank.is_err());
        assert!(
            build_chat_request(
                &spec_ep("ollama", None),
                "m",
                &[user("x")],
                &[],
                ChatOptions::default(),
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn opencode_go_sends_its_session_header_and_zen_does_not() {
        let go = build_chat_request(
            &spec_ep("opencode-go", Some(KEY)),
            "m",
            &[user("x")],
            &[],
            ChatOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            go.url,
            "https://opencode.ai/inference/go/openai/v1/chat/completions"
        );
        assert_eq!(go.header("x-opencode-session"), Some("sess-1"));
        let zen = build_chat_request(
            &spec_ep("opencode-zen", Some(KEY)),
            "m",
            &[user("x")],
            &[],
            ChatOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            zen.url,
            "https://opencode.ai/inference/openai/v1/chat/completions"
        );
        assert_eq!(zen.header("x-opencode-session"), None);
    }

    #[test]
    fn placeholders_and_bad_schemes_are_refused() {
        let e = ep(
            "azure-openai",
            "https://{resource}.openai.azure.com",
            Some(KEY),
        );
        let err = build_chat_request(&e, "dep", &[user("x")], &[], ChatOptions::default(), false)
            .unwrap_err();
        assert!(err.to_string().contains("placeholder"), "{err}");
        let e = ep("custom", "file:///etc/passwd", None);
        assert!(
            build_chat_request(&e, "m", &[user("x")], &[], ChatOptions::default(), false).is_err()
        );
        let e = ep("custom", "https://x.test/v1", None);
        assert!(
            build_chat_request(&e, "  ", &[user("x")], &[], ChatOptions::default(), false).is_err(),
            "model required"
        );
    }

    // ── Azure OpenAI ──

    #[test]
    fn azure_puts_the_deployment_in_the_url_and_not_in_the_body() {
        let req = build_chat_request(
            &spec_ep("azure-openai", Some(KEY)),
            "my gpt/4o",
            &[user("hi")],
            &[],
            ChatOptions {
                max_tokens: Some(10),
                temperature: None,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(
            req.url,
            "https://acme.openai.azure.com/openai/deployments/my%20gpt%2F4o/chat/completions?api-version=2024-10-21"
        );
        let body = req.body.unwrap();
        assert!(body.get("model").is_none());
        assert_eq!(body["max_completion_tokens"], 10);
        let embed =
            build_embeddings_request(&spec_ep("azure-openai", Some(KEY)), "emb", &["a".into()])
                .unwrap();
        assert_eq!(
            embed.url,
            "https://acme.openai.azure.com/openai/deployments/emb/embeddings?api-version=2024-10-21"
        );
    }

    // ── Anthropic ──

    #[test]
    fn anthropic_request_lifts_system_and_shapes_tools_and_tool_results() {
        let mut assistant = ChatMessage::new("assistant", "looking");
        assistant.tool_calls.push(ToolCall {
            id: "t1".into(),
            name: "search".into(),
            arguments: json!({"q":"cats"}),
        });
        assistant.tool_calls.push(ToolCall {
            id: "t2".into(),
            name: "search".into(),
            arguments: Value::String("{\"q\":\"dogs\"}".into()),
        });
        let mut r1 = ChatMessage::new("tool", "3 results");
        r1.tool_call_id = Some("t1".into());
        let mut r2 = ChatMessage::new("tool", "9 results");
        r2.tool_call_id = Some("t2".into());
        let req = build_chat_request(
            &spec_ep("anthropic", Some(KEY)),
            "claude-sonnet-5-5",
            &[
                ChatMessage::new("system", "be brief"),
                ChatMessage::new("system", "be kind"),
                user("find"),
                assistant,
                r1,
                r2,
            ],
            &[tool()],
            ChatOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(req.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
        let b = req.body.unwrap();
        assert_eq!(b["system"], "be brief\n\nbe kind");
        assert_eq!(b["max_tokens"], 4096, "Anthropic requires max_tokens");
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "system lifted out, the two tool results merged: {msgs:?}"
        );
        assert_eq!(msgs[0], json!({"role":"user","content":"find"}));
        assert_eq!(
            msgs[1]["content"][0],
            json!({"type":"text","text":"looking"})
        );
        assert_eq!(
            msgs[1]["content"][1],
            json!({"type":"tool_use","id":"t1","name":"search","input":{"q":"cats"}})
        );
        assert_eq!(
            msgs[1]["content"][2]["input"],
            json!({"q":"dogs"}),
            "a string argument is parsed"
        );
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(
            msgs[2]["content"][0],
            json!({"type":"tool_result","tool_use_id":"t1","content":"3 results"})
        );
        assert_eq!(msgs[2]["content"][1]["tool_use_id"], "t2");
        assert_eq!(
            b["tools"][0],
            json!({"name":"search","description":"Search the library","input_schema": tool().parameters})
        );
    }

    #[test]
    fn anthropic_images_become_base64_source_blocks_before_the_text() {
        let req = build_chat_request(
            &spec_ep("anthropic", Some(KEY)),
            "m",
            &[with_image("what is this")],
            &[],
            ChatOptions::default(),
            true,
        )
        .unwrap();
        let content = &req.body.unwrap()["messages"][0]["content"];
        assert_eq!(
            content[0],
            json!({"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"QUJD"}})
        );
        assert_eq!(content[1], json!({"type":"text","text":"what is this"}));
    }

    #[test]
    fn anthropic_response_text_and_tool_use_are_parsed() {
        let body = r#"{"id":"msg_1","type":"message","role":"assistant","content":[
            {"type":"text","text":"Searching "},{"type":"text","text":"now."},
            {"type":"tool_use","id":"toolu_1","name":"search","input":{"q":"cats"}}],
            "stop_reason":"tool_use","usage":{"input_tokens":3,"output_tokens":4}}"#;
        let m = parse_chat_response(ApiFamily::Anthropic, body).unwrap();
        assert_eq!(m.role, "assistant");
        assert_eq!(m.content, "Searching now.");
        assert_eq!(
            m.tool_calls,
            vec![ToolCall {
                id: "toolu_1".into(),
                name: "search".into(),
                arguments: json!({"q":"cats"})
            }]
        );
        assert!(parse_chat_response(ApiFamily::Anthropic, "{}").is_err());
    }

    #[test]
    fn openai_response_with_tool_calls_and_null_content_is_parsed() {
        let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":null,
            "tool_calls":[{"id":"c1","type":"function","function":{"name":"search","arguments":"{\"q\":\"x\"}"}}]}}]}"#;
        let m = parse_chat_response(ApiFamily::OpenAiCompat, body).unwrap();
        assert_eq!(m.content, "");
        assert_eq!(m.tool_calls[0].arguments, json!({"q":"x"}));
        assert!(parse_chat_response(ApiFamily::AzureOpenAi, r#"{"choices":[]}"#).is_err());
    }

    #[test]
    fn error_bodies_yield_the_providers_message() {
        assert_eq!(
            error_message(r#"{"error":{"message":"bad key","type":"x"}}"#).as_deref(),
            Some("bad key")
        );
        assert_eq!(error_message(r#"{"type":"error","error":{"type":"authentication_error","message":"x-api-key header is required"}}"#).as_deref(), Some("x-api-key header is required"));
        assert_eq!(
            error_message(r#"{"error":"nope"}"#).as_deref(),
            Some("nope")
        );
        assert_eq!(error_message("<html>"), None);
    }

    // ── Privacy gate ──

    #[test]
    fn every_family_refuses_images_unless_allowed() {
        for id in [
            "openai",
            "anthropic",
            "azure-openai",
            "gemini",
            "bedrock",
            "opencode-go",
            "custom",
        ] {
            let mut e = spec_ep(id, Some(KEY));
            if id == "custom" {
                e.base_url = "https://x.test/v1";
            }
            let refused = build_chat_request(
                &e,
                "m",
                &[with_image("x")],
                &[],
                ChatOptions::default(),
                false,
            );
            assert!(
                matches!(&refused, Err(PhoenixError::InvalidInput(m)) if m.contains("send_images_allowed")),
                "{id} must refuse images by default: {refused:?}"
            );
            assert!(
                build_chat_request(
                    &e,
                    "m",
                    &[with_image("x")],
                    &[],
                    ChatOptions::default(),
                    true
                )
                .is_ok(),
                "{id}"
            );
        }
    }

    #[test]
    fn the_image_refusal_comes_before_a_missing_key_or_model_error() {
        let refused = build_chat_request(
            &spec_ep("openai", None),
            "",
            &[with_image("x")],
            &[],
            ChatOptions::default(),
            false,
        );
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("send_images_allowed")
        );
    }

    #[test]
    fn openai_image_parts_are_data_urls() {
        let v = openai_message_json(&with_image("look")).unwrap();
        assert_eq!(v["content"][0], json!({"type":"text","text":"look"}));
        assert_eq!(
            v["content"][1]["image_url"]["url"],
            "data:image/jpeg;base64,QUJD"
        );
    }

    #[test]
    fn debug_output_masks_credentials() {
        let req = build_chat_request(
            &spec_ep("anthropic", Some(KEY)),
            "m",
            &[user("x")],
            &[],
            ChatOptions::default(),
            false,
        )
        .unwrap();
        let shown = format!("{req:?} {:?}", spec_ep("openai", Some(KEY)));
        assert!(!shown.contains(KEY), "{shown}");
        assert!(shown.contains("[REDACTED]"));
        for id in ["openai", "azure-openai", "gemini"] {
            let r = build_chat_request(
                &spec_ep(id, Some(KEY)),
                "m",
                &[user("x")],
                &[],
                ChatOptions::default(),
                false,
            )
            .unwrap();
            assert!(!format!("{r:?}").contains(KEY), "{id}");
        }
    }

    // ── Embeddings ──

    #[test]
    fn embeddings_request_and_response() {
        let req = build_embeddings_request(
            &spec_ep("openai", Some(KEY)),
            "text-embedding-3-small",
            &["a".into(), "b".into()],
        )
        .unwrap();
        assert_eq!(req.url, "https://api.openai.com/v1/embeddings");
        assert_eq!(
            req.body.unwrap(),
            json!({"model":"text-embedding-3-small","input":["a","b"]})
        );
        let out = parse_embeddings_response(
            r#"{"data":[{"index":1,"embedding":[3,4]},{"index":0,"embedding":[1.5,2]}]}"#,
        )
        .unwrap();
        assert_eq!(
            out,
            vec![vec![1.5, 2.0], vec![3.0, 4.0]],
            "ordered by index"
        );
        assert!(parse_embeddings_response(r#"{"data":[{"embedding":["x"]}]}"#).is_err());
    }

    #[test]
    fn providers_without_embeddings_refuse_them() {
        for id in ["anthropic", "deepseek", "groq"] {
            let e = build_embeddings_request(&spec_ep(id, Some(KEY)), "m", &["a".into()]);
            assert!(e.is_err(), "{id}");
        }
    }

    // ── Model lists ──

    #[test]
    fn model_list_requests_use_the_right_url_and_auth() {
        let r = |id: &str| build_models_request(&spec_ep(id, Some(KEY))).unwrap();
        assert_eq!(r("openai").unwrap().url, "https://api.openai.com/v1/models");
        let anthropic = r("anthropic").unwrap();
        assert_eq!(
            anthropic.url,
            "https://api.anthropic.com/v1/models?limit=1000"
        );
        assert_eq!(anthropic.header("x-api-key"), Some(KEY));
        // Gemini's list is the native API: key in a header, never in the URL.
        let gemini = r("gemini").unwrap();
        assert!(
            gemini
                .url
                .starts_with("https://generativelanguage.googleapis.com/v1beta/models"),
            "{}",
            gemini.url
        );
        assert!(!gemini.url.contains(KEY) && !gemini.url.contains("key="));
        assert_eq!(gemini.header("x-goog-api-key"), Some(KEY));
        assert_eq!(gemini.header("authorization"), None);
        assert_eq!(
            r("opencode-zen").unwrap().url,
            "https://opencode.ai/inference/v1/models"
        );
        assert_eq!(
            r("opencode-go").unwrap().url,
            "https://opencode.ai/inference/go/v1/models"
        );
        assert!(r("perplexity").is_none() && r("azure-openai").is_none());
    }

    #[test]
    fn key_checks_pick_an_authenticated_endpoint_or_defer_to_a_chat_ping() {
        let check = |id: &str| build_key_check_request(&spec_ep(id, Some(KEY))).unwrap();
        assert_eq!(
            check("openrouter").unwrap().url,
            "https://openrouter.ai/api/v1/key",
            "its model list is public"
        );
        assert!(
            check("opencode-zen").is_none(),
            "a public list proves nothing: ping instead"
        );
        assert_eq!(
            check("openai").unwrap().url,
            "https://api.openai.com/v1/models"
        );
        assert!(check("perplexity").is_none());
    }

    #[test]
    fn opencode_list_keeps_only_models_the_account_can_call() {
        let zen = providers::find("opencode-zen").unwrap();
        let models = parse_models_response(zen, OPENCODE_MODELS).unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert!(
            ids.contains(&"big-pickle"),
            "chat-completions chat model: {ids:?}"
        );
        assert!(
            ids.contains(&"text-embedding-3-small"),
            "embedding model: {ids:?}"
        );
        for dropped in [
            "claude-fable-5",
            "gpt-5",
            "gemini-3.5-flash",
            "jev-1.13",
            "seedance-2.5",
            "gpt-transcribe",
        ] {
            assert!(
                !ids.contains(&dropped),
                "{dropped} is not callable here: {ids:?}"
            );
        }
        let embed = models
            .iter()
            .find(|m| m.id == "text-embedding-3-small")
            .unwrap();
        assert_eq!(embed.kind, ModelKind::Embedding);
        let chat = models.iter().find(|m| m.id == "big-pickle").unwrap();
        assert_eq!(
            (chat.kind, chat.vision, chat.tools),
            (ModelKind::Chat, Some(false), Some(true))
        );
        assert_eq!(chat.context, Some(200_000));

        // The Claude entry of the same list answers to the Messages API.
        let claude = providers::find("opencode-zen-claude").unwrap();
        let ids: Vec<String> = parse_models_response(claude, OPENCODE_MODELS)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["claude-fable-5"]);
    }

    #[test]
    fn openrouter_list_reads_modalities_and_parameters() {
        let spec = providers::find("openrouter").unwrap();
        let models = parse_models_response(spec, OPENROUTER_MODELS).unwrap();
        let mini = models
            .iter()
            .find(|m| m.id == "openai/gpt-4o-mini")
            .unwrap();
        assert_eq!(mini.vision, Some(true));
        assert_eq!(mini.tools, Some(true));
        assert_eq!(mini.context, Some(128_000));
        assert!(mini.fits(Task::Chat) && mini.fits(Task::Vision) && !mini.fits(Task::Embeddings));
        if let Some(text_only) = models.iter().find(|m| m.vision == Some(false)) {
            assert!(text_only.fits(Task::Chat) && !text_only.fits(Task::Vision));
        }
    }

    #[test]
    fn gemini_native_list_splits_chat_from_embedding_models() {
        let body = r#"{"models":[
          {"name":"models/gemini-2.5-flash","displayName":"Gemini 2.5 Flash","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent","countTokens"]},
          {"name":"models/gemini-embedding-001","displayName":"Embedding","supportedGenerationMethods":["embedContent"]},
          {"name":"models/imagen-4","supportedGenerationMethods":["predict"]}]}"#;
        let models = parse_models_response(providers::find("gemini").unwrap(), body).unwrap();
        assert_eq!(models.len(), 2, "predict-only models are dropped");
        let flash = models.iter().find(|m| m.id == "gemini-2.5-flash").unwrap();
        assert_eq!(
            (flash.kind, flash.vision, flash.context),
            (ModelKind::Chat, Some(true), Some(1_048_576))
        );
        assert_eq!(
            models
                .iter()
                .find(|m| m.id == "gemini-embedding-001")
                .unwrap()
                .kind,
            ModelKind::Embedding
        );
    }

    #[test]
    fn anthropic_and_openai_style_lists_parse() {
        let a = parse_models_response(
            providers::find("anthropic").unwrap(),
            r#"{"data":[{"type":"model","id":"claude-sonnet-5-5","display_name":"Claude Sonnet 5.5"}],"has_more":false}"#,
        )
        .unwrap();
        assert_eq!(a[0].name.as_deref(), Some("Claude Sonnet 5.5"));
        assert_eq!(a[0].vision, Some(true));
        let o = parse_models_response(
            providers::find("openai").unwrap(),
            r#"{"object":"list","data":[{"id":"gpt-4o","object":"model"},{"id":"text-embedding-3-large"},{"id":"whisper-1"},{"id":"gpt-4o"}]}"#,
        )
        .unwrap();
        let kinds: Vec<(&str, ModelKind)> = o.iter().map(|m| (m.id.as_str(), m.kind)).collect();
        assert_eq!(
            kinds,
            [
                ("gpt-4o", ModelKind::Chat),
                ("text-embedding-3-large", ModelKind::Embedding),
                ("whisper-1", ModelKind::Other)
            ],
            "sorted, deduplicated"
        );
        assert!(parse_models_response(providers::find("openai").unwrap(), "not json").is_err());
        assert!(
            parse_models_response(providers::find("openai").unwrap(), r#"{"unexpected":true}"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ollama_tags_mark_vision_from_the_clip_family() {
        let body = r#"{"models":[
          {"name":"qwen3:8b","size":5000000000,"details":{"families":["qwen3"]}},
          {"name":"llava:7b","details":{"families":["llama","clip"]}},
          {"name":"nomic-embed-text:latest","details":{}}]}"#;
        let spec = ProviderSpec {
            models_format: ModelListFormat::Ollama,
            ..*providers::find("ollama").unwrap()
        };
        let models = parse_models_response(&spec, body).unwrap();
        let by = |id: &str| models.iter().find(|m| m.id == id).unwrap().clone();
        assert_eq!(by("llava:7b").vision, Some(true));
        assert_eq!(by("nomic-embed-text:latest").kind, ModelKind::Embedding);
        assert_eq!(by("qwen3:8b").vision, None);
    }

    #[test]
    fn task_filtering_hides_the_wrong_kind_and_keeps_unknown_vision() {
        let m = |kind, vision| ModelInfo {
            id: "x".into(),
            name: None,
            kind,
            vision,
            tools: None,
            context: None,
        };
        assert!(
            m(ModelKind::Chat, None).fits(Task::Vision),
            "unknown vision is offered"
        );
        assert!(!m(ModelKind::Chat, Some(false)).fits(Task::Vision));
        assert!(!m(ModelKind::Embedding, None).fits(Task::Chat));
        assert!(m(ModelKind::Embedding, None).fits(Task::Embeddings));
        assert!(!m(ModelKind::Other, None).fits(Task::Chat));
    }

    #[test]
    fn id_heuristics_are_conservative() {
        assert_eq!(
            classify_model_id("text-embedding-3-small").0,
            ModelKind::Embedding
        );
        assert_eq!(classify_model_id("BAAI/bge-m3").0, ModelKind::Embedding);
        assert_eq!(classify_model_id("whisper-large-v3").0, ModelKind::Other);
        assert_eq!(classify_model_id("llama-3.3-70b"), (ModelKind::Chat, None));
        assert_eq!(
            classify_model_id("qwen3-vl:8b"),
            (ModelKind::Chat, Some(true))
        );
        assert_eq!(
            classify_model_id("gpt-4o-mini"),
            (ModelKind::Chat, Some(true))
        );
    }

    #[test]
    fn local_servers_are_probed_on_their_root() {
        assert_eq!(
            local_probe_urls("http://127.0.0.1:11434/v1"),
            (
                "http://127.0.0.1:11434/api/tags".to_string(),
                "http://127.0.0.1:11434/v1/models".to_string()
            )
        );
        assert_eq!(
            local_probe_urls("http://localhost:1234").1,
            "http://localhost:1234/v1/models"
        );
    }
}
