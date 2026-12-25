//! The provider registry: one data row per model provider (id, base URL, auth style, model-list
//! endpoint, capability flags) so adding a provider is a data change, not a code change.
//!
//! Almost every hosted provider speaks the OpenAI chat-completions dialect, so one wire family
//! ([`ApiFamily::OpenAiCompat`]) covers them. Only APIs that truly differ get their own family:
//! Anthropic's Messages API and Azure OpenAI's deployment-scoped URLs. Gemini and Amazon Bedrock
//! both publish an OpenAI-compatible endpoint (their docs say so), so they use the shared
//! family and differ only in data (base URL, auth header, model-list format).
//!
//! Every row carries a [`Verification`] level saying how far its URL and auth were checked
//! against the provider's own documentation, so an unverified entry is never presented as sure.
//! Request building and response parsing live in [`crate::wire`]; nothing here touches the
//! network.

use serde::{Deserialize, Serialize};

/// Which request/response dialect a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiFamily {
    /// `POST {base}/chat/completions` with OpenAI-shaped messages, tools and responses.
    OpenAiCompat,
    /// Anthropic's `POST {base}/messages`.
    Anthropic,
    /// Azure OpenAI: `{base}/openai/deployments/{deployment}/chat/completions?api-version=…`.
    AzureOpenAi,
}

/// How the API key is attached to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStyle {
    /// No key (local servers).
    None,
    /// `Authorization: Bearer <key>`.
    Bearer,
    /// `x-api-key: <key>` (Anthropic).
    XApiKey,
    /// `api-key: <key>` (Azure OpenAI).
    ApiKeyHeader,
    /// `x-goog-api-key: <key>` (Google's native API). The key is never put in the URL.
    GoogleApiKey,
}

/// The shape of a provider's model-list response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelListFormat {
    /// The provider offers no model list: the model id is typed in.
    None,
    /// `{"data": [{"id": …}]}` (OpenAI and most compatible servers; OpenRouter's extra
    /// `architecture` metadata is read when present).
    OpenAi,
    /// OpenAI-shaped, plus OpenCode's `type`, `modalities` and per-model `api` map.
    OpenCode,
    /// Google's native `{"models": [{"name": "models/…", "supportedGenerationMethods": […]}]}`.
    Gemini,
    /// Anthropic's `{"data": [{"id", "display_name"}]}`.
    Anthropic,
    /// Ollama's native `/api/tags`: `{"models": [{"name": …}]}`.
    Ollama,
}

/// How far a registry row's URL and auth were confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    /// Read in the provider's official documentation, and the host answered at the documented
    /// path (an unauthenticated call got a 401/403, not a 404).
    Docs,
    /// The host answers at this path (a 401/403, or 200 for a public list), but the
    /// documentation page could not be read to confirm the details.
    Probe,
    /// Could not be checked. The UI says so.
    Unverified,
}

/// Where a provider sits in the Add-provider list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderGroup {
    /// A model maker's own API.
    Hosted,
    /// A gateway or inference host that serves many makers' models.
    Gateway,
    /// A cloud platform's managed service (the base URL has a placeholder to fill).
    Cloud,
    /// A server on this machine (Ollama, LM Studio, llama.cpp, vLLM).
    Local,
    /// Any OpenAI-compatible endpoint.
    Custom,
}

impl ProviderGroup {
    pub fn label(self) -> &'static str {
        match self {
            ProviderGroup::Hosted => "Model makers",
            ProviderGroup::Gateway => "Gateways and inference hosts",
            ProviderGroup::Cloud => "Cloud platforms",
            ProviderGroup::Local => "On this computer",
            ProviderGroup::Custom => "Anything else",
        }
    }
}

/// What a provider's API can do at all. Per-model limits are narrower: see
/// [`crate::wire::ModelInfo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub chat: bool,
    pub vision: bool,
    /// Tool / function calling.
    pub tools: bool,
    pub embeddings: bool,
    /// Server-sent-event streaming (`stream: true`), which `ProviderClient::chat_stream` uses.
    pub streaming: bool,
}

impl Capabilities {
    const fn new(chat: bool, vision: bool, tools: bool, embeddings: bool, streaming: bool) -> Self {
        Self {
            chat,
            vision,
            tools,
            embeddings,
            streaming,
        }
    }
    /// Chat, vision, tools and streaming; no embeddings endpoint.
    const CHAT_VISION: Self = Self::new(true, true, true, false, true);
    /// As [`Self::CHAT_VISION`] plus embeddings.
    const FULL: Self = Self::new(true, true, true, true, true);
    /// Text-only chat with tools and streaming.
    const TEXT: Self = Self::new(true, false, true, false, true);
}

/// A header value that is fixed or generated per client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderValue {
    Static(&'static str),
    /// A stable random id for this client (OpenCode Go routes and caches on it).
    SessionId,
}

/// One row of the registry.
#[derive(Debug, Clone, Copy)]
pub struct ProviderSpec {
    /// Stable id, also the `kind` stored in a saved account.
    pub id: &'static str,
    pub name: &'static str,
    pub group: ProviderGroup,
    pub family: ApiFamily,
    /// The default base URL. `{region}` / `{resource}` placeholders must be filled by the user
    /// before the account is usable ([`Self::base_url_has_placeholder`]).
    pub base_url: &'static str,
    /// The path after the base URL for chat (`/chat/completions`, `/messages`).
    pub chat_path: &'static str,
    /// The path after the base URL for embeddings, `""` when the provider has none.
    pub embeddings_path: &'static str,
    /// The model-list URL: `""` for none, a path starting with `/` (after the base URL) or an
    /// absolute `https://…` URL when the list lives off the chat base (OpenCode, Gemini).
    pub models_url: &'static str,
    pub models_format: ModelListFormat,
    /// When a model list is filtered by the `api` map of each entry (OpenCode lists models the
    /// shared client cannot call), the `api` key a model must offer.
    pub models_require_api: &'static str,
    /// Whether the model list answers without a key (so listing proves nothing about the key).
    pub models_public: bool,
    /// An authenticated endpoint after the base URL that only checks the key (`""` for none).
    pub check_path: &'static str,
    pub auth: AuthStyle,
    /// The auth style of the model-list call when it differs from [`Self::auth`].
    pub models_auth: Option<AuthStyle>,
    /// The conventional environment variable holding the key (`""` for none). Read as a key
    /// source when no key was entered in the app.
    pub key_env: &'static str,
    /// Whether the provider needs a key at all.
    pub needs_key: bool,
    pub caps: Capabilities,
    /// A few model ids to offer when the provider has no model list. Suggestions only: the
    /// provider's catalogue moves, and any id can be typed.
    pub suggested_models: &'static [&'static str],
    pub extra_headers: &'static [(&'static str, HeaderValue)],
    pub verification: Verification,
    pub docs_url: &'static str,
    /// One line shown with the provider (quirks, what to fill in).
    pub note: &'static str,
}

impl ProviderSpec {
    /// Whether the default base URL still has a `{placeholder}` the user must fill.
    pub fn base_url_has_placeholder(&self) -> bool {
        self.base_url.contains('{')
    }

    /// Whether the provider can list its models.
    pub fn lists_models(&self) -> bool {
        self.models_format != ModelListFormat::None && !self.models_url.is_empty()
    }

    /// The absolute model-list URL for an account at `base_url`.
    pub fn models_url_resolved(&self, base_url: &str) -> String {
        if self.models_url.starts_with("https://") {
            self.models_url.to_string()
        } else {
            format!("{}{}", base_url.trim_end_matches('/'), self.models_url)
        }
    }

    /// Whether this provider runs on this machine by default.
    pub fn is_local(&self) -> bool {
        self.group == ProviderGroup::Local
    }
}

const NO_HEADERS: &[(&str, HeaderValue)] = &[];
const OPENAI_CHAT: &str = "/chat/completions";
const OPENAI_EMBED: &str = "/embeddings";

/// Defaults shared by most OpenAI-compatible rows. Each row spells out what differs.
const BASE: ProviderSpec = ProviderSpec {
    id: "",
    name: "",
    group: ProviderGroup::Hosted,
    family: ApiFamily::OpenAiCompat,
    base_url: "",
    chat_path: OPENAI_CHAT,
    embeddings_path: "",
    models_url: "/models",
    models_format: ModelListFormat::OpenAi,
    models_require_api: "",
    models_public: false,
    check_path: "",
    auth: AuthStyle::Bearer,
    models_auth: None,
    key_env: "",
    needs_key: true,
    caps: Capabilities::CHAT_VISION,
    suggested_models: &[],
    extra_headers: NO_HEADERS,
    verification: Verification::Docs,
    docs_url: "",
    note: "",
};

/// The registry. Order is the order of the Add-provider list within a group.
pub static REGISTRY: &[ProviderSpec] = &[
    // ── Model makers ────────────────────────────────────────────────────────────────
    ProviderSpec {
        id: "openai",
        name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        embeddings_path: OPENAI_EMBED,
        key_env: "OPENAI_API_KEY",
        caps: Capabilities::FULL,
        verification: Verification::Probe,
        docs_url: "https://platform.openai.com/docs/api-reference",
        ..BASE
    },
    ProviderSpec {
        id: "anthropic",
        name: "Anthropic",
        family: ApiFamily::Anthropic,
        base_url: "https://api.anthropic.com/v1",
        chat_path: "/messages",
        models_url: "/models?limit=1000",
        models_format: ModelListFormat::Anthropic,
        auth: AuthStyle::XApiKey,
        key_env: "ANTHROPIC_API_KEY",
        docs_url: "https://docs.anthropic.com/en/api/messages",
        note: "Native Messages API (x-api-key, anthropic-version 2023-06-01).",
        ..BASE
    },
    ProviderSpec {
        id: "gemini",
        name: "Google Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        embeddings_path: OPENAI_EMBED,
        // The compatibility endpoint carries chat; the model list comes from the native API,
        // which says which models can embed or generate.
        models_url: "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000",
        models_format: ModelListFormat::Gemini,
        models_auth: Some(AuthStyle::GoogleApiKey),
        key_env: "GEMINI_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://ai.google.dev/gemini-api/docs/openai",
        note: "Uses Google's OpenAI-compatible endpoint for chat and embeddings.",
        ..BASE
    },
    ProviderSpec {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com",
        key_env: "DEEPSEEK_API_KEY",
        caps: Capabilities::TEXT,
        docs_url: "https://api-docs.deepseek.com/",
        note: "No /v1 in the base URL.",
        ..BASE
    },
    ProviderSpec {
        id: "mistral",
        name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        embeddings_path: OPENAI_EMBED,
        key_env: "MISTRAL_API_KEY",
        caps: Capabilities::FULL,
        verification: Verification::Probe,
        docs_url: "https://docs.mistral.ai/api/",
        ..BASE
    },
    ProviderSpec {
        id: "xai",
        name: "xAI (Grok)",
        base_url: "https://api.x.ai/v1",
        key_env: "XAI_API_KEY",
        docs_url: "https://docs.x.ai/docs/api-reference",
        ..BASE
    },
    ProviderSpec {
        id: "moonshot",
        name: "Moonshot (Kimi)",
        base_url: "https://api.moonshot.ai/v1",
        key_env: "MOONSHOT_API_KEY",
        docs_url: "https://platform.moonshot.ai/docs/guide/start-using-kimi-api",
        note: "International endpoint. Accounts made on moonshot.cn use https://api.moonshot.cn/v1.",
        ..BASE
    },
    ProviderSpec {
        id: "qwen",
        name: "Qwen (DashScope, international)",
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        embeddings_path: OPENAI_EMBED,
        key_env: "DASHSCOPE_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://www.alibabacloud.com/help/en/model-studio/compatibility-of-openai-with-dashscope",
        ..BASE
    },
    ProviderSpec {
        id: "qwen-cn",
        name: "Qwen (DashScope, China)",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        embeddings_path: OPENAI_EMBED,
        key_env: "DASHSCOPE_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://www.alibabacloud.com/help/en/model-studio/compatibility-of-openai-with-dashscope",
        note: "Mainland China region; keys are not shared with the international endpoint.",
        ..BASE
    },
    ProviderSpec {
        id: "zhipu",
        name: "Zhipu / Z.ai (GLM)",
        base_url: "https://api.z.ai/api/paas/v4",
        embeddings_path: OPENAI_EMBED,
        key_env: "ZAI_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://docs.z.ai/guides/develop/http/introduction",
        note: "International endpoint. Accounts on bigmodel.cn use https://open.bigmodel.cn/api/paas/v4.",
        ..BASE
    },
    ProviderSpec {
        id: "perplexity",
        name: "Perplexity",
        base_url: "https://api.perplexity.ai",
        // Perplexity's chat path has no /v1; its model list is not exposed.
        models_url: "",
        models_format: ModelListFormat::None,
        key_env: "PERPLEXITY_API_KEY",
        caps: Capabilities::new(true, false, false, false, true),
        suggested_models: &["sonar", "sonar-pro"],
        docs_url: "https://docs.perplexity.ai/api-reference/chat-completions-post",
        note: "Search-grounded chat. No model list: type the model id.",
        ..BASE
    },
    // ── Gateways and inference hosts ────────────────────────────────────────────────
    ProviderSpec {
        id: "openrouter",
        name: "OpenRouter",
        group: ProviderGroup::Gateway,
        base_url: "https://openrouter.ai/api/v1",
        embeddings_path: OPENAI_EMBED,
        models_public: true,
        check_path: "/key",
        key_env: "OPENROUTER_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://openrouter.ai/docs/api-reference/overview",
        ..BASE
    },
    ProviderSpec {
        id: "opencode-zen",
        name: "OpenCode Zen",
        group: ProviderGroup::Gateway,
        base_url: "https://opencode.ai/inference/openai/v1",
        embeddings_path: OPENAI_EMBED,
        // The list is shared by every Zen endpoint; only entries that offer the
        // chat-completions API can be called through this client.
        models_url: "https://opencode.ai/inference/v1/models",
        models_format: ModelListFormat::OpenCode,
        models_require_api: "chat-completions",
        models_public: true,
        key_env: "OPENCODE_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://opencode.ai/docs/zen/",
        note: "Chat-completions models. Claude models are under OpenCode Zen (Claude); GPT models use the Responses API, which Suzaku does not call.",
        ..BASE
    },
    ProviderSpec {
        id: "opencode-zen-claude",
        name: "OpenCode Zen (Claude)",
        group: ProviderGroup::Gateway,
        family: ApiFamily::Anthropic,
        base_url: "https://opencode.ai/inference/anthropic/v1",
        chat_path: "/messages",
        models_url: "https://opencode.ai/inference/v1/models",
        models_format: ModelListFormat::OpenCode,
        models_require_api: "messages",
        models_public: true,
        // Zen's Messages endpoint is the Anthropic dialect. It accepts the Anthropic header
        // (and a bearer token too: both were answered with "Invalid credential" for a fake key,
        // and "Missing API key" for none).
        auth: AuthStyle::XApiKey,
        key_env: "OPENCODE_API_KEY",
        caps: Capabilities::CHAT_VISION,
        docs_url: "https://opencode.ai/docs/zen/",
        note: "Zen's Messages-API models (Claude and others), same OpenCode key.",
        ..BASE
    },
    ProviderSpec {
        id: "opencode-go",
        name: "OpenCode Go",
        group: ProviderGroup::Gateway,
        base_url: "https://opencode.ai/inference/go/openai/v1",
        embeddings_path: OPENAI_EMBED,
        models_url: "https://opencode.ai/inference/go/v1/models",
        models_format: ModelListFormat::OpenCode,
        models_require_api: "chat-completions",
        models_public: true,
        key_env: "OPENCODE_API_KEY",
        caps: Capabilities::FULL,
        // Go routes chat on a stable per-conversation id; embeddings do not need it.
        extra_headers: &[("x-opencode-session", HeaderValue::SessionId)],
        docs_url: "https://opencode.ai/docs/go/",
        note: "Subscription plan for open coding models. Sends a stable x-opencode-session header.",
        ..BASE
    },
    ProviderSpec {
        id: "groq",
        name: "Groq",
        group: ProviderGroup::Gateway,
        base_url: "https://api.groq.com/openai/v1",
        key_env: "GROQ_API_KEY",
        docs_url: "https://console.groq.com/docs/openai",
        ..BASE
    },
    ProviderSpec {
        id: "together",
        name: "Together AI",
        group: ProviderGroup::Gateway,
        base_url: "https://api.together.ai/v1",
        embeddings_path: OPENAI_EMBED,
        key_env: "TOGETHER_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://docs.together.ai/docs/openai-api-compatibility",
        ..BASE
    },
    ProviderSpec {
        id: "fireworks",
        name: "Fireworks AI",
        group: ProviderGroup::Gateway,
        base_url: "https://api.fireworks.ai/inference/v1",
        embeddings_path: OPENAI_EMBED,
        key_env: "FIREWORKS_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://docs.fireworks.ai/tools-sdks/openai-compatibility",
        ..BASE
    },
    ProviderSpec {
        id: "cerebras",
        name: "Cerebras",
        group: ProviderGroup::Gateway,
        base_url: "https://api.cerebras.ai/v1",
        key_env: "CEREBRAS_API_KEY",
        caps: Capabilities::TEXT,
        docs_url: "https://inference-docs.cerebras.ai/resources/openai",
        ..BASE
    },
    // ── Cloud platforms ─────────────────────────────────────────────────────────────
    ProviderSpec {
        id: "azure-openai",
        name: "Azure OpenAI",
        group: ProviderGroup::Cloud,
        family: ApiFamily::AzureOpenAi,
        base_url: "https://{resource}.openai.azure.com",
        embeddings_path: OPENAI_EMBED,
        // Deployments cannot be listed with a resource key: type the deployment name.
        models_url: "",
        models_format: ModelListFormat::None,
        auth: AuthStyle::ApiKeyHeader,
        key_env: "AZURE_OPENAI_API_KEY",
        caps: Capabilities::FULL,
        docs_url: "https://learn.microsoft.com/en-us/azure/ai-foundry/openai/reference",
        note: "Replace {resource} with your resource name. The \"model\" is your deployment name. API version 2024-10-21.",
        ..BASE
    },
    ProviderSpec {
        id: "bedrock",
        name: "Amazon Bedrock",
        group: ProviderGroup::Cloud,
        base_url: "https://bedrock-runtime.{region}.amazonaws.com/openai/v1",
        key_env: "",
        caps: Capabilities::new(true, true, true, false, true),
        docs_url: "https://docs.aws.amazon.com/bedrock/latest/userguide/inference-chat-completions.html",
        note: "Replace {region} (for example us-east-1). Uses a Bedrock API key (bearer token) with Bedrock's OpenAI-compatible endpoint; IAM/SigV4 credentials are not supported.",
        ..BASE
    },
    // ── On this computer ────────────────────────────────────────────────────────────
    ProviderSpec {
        id: "ollama",
        name: "Ollama",
        group: ProviderGroup::Local,
        base_url: "http://127.0.0.1:11434/v1",
        embeddings_path: OPENAI_EMBED,
        needs_key: false,
        auth: AuthStyle::None,
        caps: Capabilities::FULL,
        docs_url: "https://docs.ollama.com/api/openai-compatibility",
        note: "Lists the models you have pulled.",
        ..BASE
    },
    ProviderSpec {
        id: "lmstudio",
        name: "LM Studio",
        group: ProviderGroup::Local,
        base_url: "http://127.0.0.1:1234/v1",
        embeddings_path: OPENAI_EMBED,
        needs_key: false,
        auth: AuthStyle::None,
        caps: Capabilities::FULL,
        docs_url: "https://lmstudio.ai/docs/app/api/endpoints/openai",
        note: "Start the local server in LM Studio first.",
        ..BASE
    },
    ProviderSpec {
        id: "llamacpp",
        name: "llama.cpp server",
        group: ProviderGroup::Local,
        base_url: "http://127.0.0.1:8080/v1",
        embeddings_path: OPENAI_EMBED,
        needs_key: false,
        auth: AuthStyle::None,
        caps: Capabilities::FULL,
        docs_url: "https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md",
        note: "llama-server. Suzaku can install and run it for you under Local models.",
        ..BASE
    },
    ProviderSpec {
        id: "vllm",
        name: "vLLM",
        group: ProviderGroup::Local,
        base_url: "http://127.0.0.1:8000/v1",
        embeddings_path: OPENAI_EMBED,
        needs_key: false,
        auth: AuthStyle::Bearer,
        caps: Capabilities::FULL,
        // Paths (/v1/chat/completions, /v1/embeddings, /v1/models) are in vLLM's docs; its
        // default port is the one vLLM's CLI uses and was not on the page that was read.
        verification: Verification::Probe,
        docs_url: "https://docs.vllm.ai/en/latest/serving/online_serving/",
        note: "Add a key only if the server was started with --api-key.",
        ..BASE
    },
    // ── Anything else ───────────────────────────────────────────────────────────────
    ProviderSpec {
        id: "custom",
        name: "Custom OpenAI-compatible",
        group: ProviderGroup::Custom,
        base_url: "https://",
        embeddings_path: OPENAI_EMBED,
        needs_key: false,
        caps: Capabilities::FULL,
        verification: Verification::Unverified,
        docs_url: "",
        note: "Any endpoint that serves /chat/completions. Enter the base URL (usually ending in /v1) and a key if it needs one.",
        ..BASE
    },
];

/// The registry row with this id.
pub fn find(id: &str) -> Option<&'static ProviderSpec> {
    REGISTRY.iter().find(|p| p.id == id)
}

/// The Custom OpenAI-compatible row, the fallback for an account whose `kind` is unknown (an
/// older config, or one from a newer version).
pub fn custom() -> &'static ProviderSpec {
    find("custom").expect("the registry always has a custom row")
}

fn endpoint_url(url: &str) -> Option<reqwest::Url> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains('@')
        || url.contains('\\')
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    parsed.host_str()?;
    Some(parsed)
}

/// The HTTP client's canonical destination, including scheme and non-default port.
pub fn url_origin(url: &str) -> Option<String> {
    Some(endpoint_url(url)?.origin().ascii_serialization())
}

/// The canonical host, without port or IPv6 brackets.
pub fn url_host(url: &str) -> Option<String> {
    Some(
        endpoint_url(url)?
            .host_str()?
            .trim_matches(['[', ']'])
            .to_owned(),
    )
}

/// Whether `url` points at this machine (loopback). Decides the privacy default: library media
/// never goes to a host that is not this machine unless the user chose that account for the
/// task. The decision is made from the actual host, never from the preset a row came from,
/// because an "Ollama" account can point anywhere.
pub fn is_loopback_url(url: &str) -> bool {
    // Do not treat abbreviated, encoded or numeric aliases as local addresses.
    let Some(raw) = url
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
    else {
        return false;
    };
    let host = if let Some(v6) = raw.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        raw.split(':').next().unwrap_or("")
    };
    is_loopback_host(&host.to_ascii_lowercase())
        && url_host(url).is_some_and(|h| is_loopback_host(&h))
}

/// Whether `host` is `localhost` or an IP literal on the loopback interface (all of 127.0.0.0/8,
/// `::1`, and an IPv4-mapped loopback). The host is parsed, never prefix-matched: a DNS name such
/// as `127.a.attacker.com` is not an address and is remote.
pub fn is_loopback_host(host: &str) -> bool {
    use std::net::IpAddr;
    if host == "localhost" {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Whether sending `key_env`'s key to `base_url` is what the user would expect: a registry
/// provider's own host that uses that variable, or this machine.
pub fn key_destination_is_familiar(key_env: &str, base_url: &str) -> bool {
    let Some(origin) = url_origin(base_url) else {
        return false;
    };
    if is_loopback_url(base_url) {
        return true;
    }
    REGISTRY.iter().any(|p| {
        !p.key_env.is_empty()
            && p.key_env == key_env
            && (url_origin(p.base_url).as_deref() == Some(origin.as_str())
                || (p.models_url.starts_with("https://")
                    && url_origin(p.models_url).as_deref() == Some(origin.as_str())))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_and_rows_are_complete() {
        let mut seen = HashSet::new();
        for p in REGISTRY {
            assert!(seen.insert(p.id), "duplicate id {}", p.id);
            assert!(!p.id.is_empty() && !p.name.is_empty(), "{}", p.id);
            assert!(
                p.id.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "id shape: {}",
                p.id
            );
            assert!(p.caps.chat, "{} must chat", p.id);
            assert!(
                !p.chat_path.is_empty() && p.chat_path.starts_with('/'),
                "{}",
                p.id
            );
            assert!(
                p.base_url.starts_with("https://") || p.base_url.starts_with("http://"),
                "{}: base url scheme",
                p.id
            );
        }
        assert!(REGISTRY.len() >= 24, "the brief's provider list is covered");
    }

    #[test]
    fn the_requested_providers_are_present() {
        for id in [
            "openai",
            "anthropic",
            "gemini",
            "openrouter",
            "deepseek",
            "opencode-zen",
            "opencode-go",
            "mistral",
            "groq",
            "xai",
            "together",
            "fireworks",
            "cerebras",
            "perplexity",
            "moonshot",
            "qwen",
            "zhipu",
            "azure-openai",
            "bedrock",
            "ollama",
            "lmstudio",
            "llamacpp",
            "vllm",
            "custom",
        ] {
            assert!(find(id).is_some(), "missing provider {id}");
        }
    }

    #[test]
    fn remote_hosted_providers_use_https_and_local_ones_are_loopback() {
        for p in REGISTRY {
            if p.group == ProviderGroup::Local {
                assert!(
                    is_loopback_url(p.base_url),
                    "{} default is this machine",
                    p.id
                );
                assert!(!p.needs_key || p.id == "vllm", "{}", p.id);
            } else if p.id != "custom" {
                assert!(p.base_url.starts_with("https://"), "{} must be https", p.id);
                assert!(!is_loopback_url(p.base_url), "{}", p.id);
            }
        }
    }

    #[test]
    fn keyed_providers_have_an_auth_style_and_keyless_ones_do_not_demand_a_key() {
        for p in REGISTRY {
            if p.needs_key {
                assert_ne!(
                    p.auth,
                    AuthStyle::None,
                    "{} needs a key but sends none",
                    p.id
                );
            }
            if p.auth == AuthStyle::None {
                assert!(!p.needs_key, "{}", p.id);
            }
        }
    }

    #[test]
    fn model_list_rows_are_consistent() {
        for p in REGISTRY {
            assert_eq!(
                p.models_format == ModelListFormat::None,
                p.models_url.is_empty(),
                "{}: a format without a URL (or the reverse)",
                p.id
            );
            if !p.models_url.is_empty() {
                assert!(
                    p.models_url.starts_with('/') || p.models_url.starts_with("https://"),
                    "{}: models_url is a path or an absolute https URL",
                    p.id
                );
            }
            // Required-api filtering only exists for the OpenCode list.
            assert_eq!(
                !p.models_require_api.is_empty(),
                p.models_format == ModelListFormat::OpenCode,
                "{}",
                p.id
            );
            if !p.models_public && !p.models_url.is_empty() && p.needs_key {
                assert!(
                    p.models_auth.is_some() || p.auth != AuthStyle::None,
                    "{}",
                    p.id
                );
            }
        }
    }

    #[test]
    fn embeddings_capability_matches_an_embeddings_path() {
        for p in REGISTRY {
            if p.caps.embeddings {
                assert!(!p.embeddings_path.is_empty(), "{} claims embeddings", p.id);
            } else {
                assert!(
                    p.embeddings_path.is_empty(),
                    "{} has a path but no capability",
                    p.id
                );
            }
        }
    }

    #[test]
    fn key_env_names_are_shaped_like_key_variables_and_not_cloud_credentials() {
        for p in REGISTRY {
            if p.key_env.is_empty() {
                continue;
            }
            assert!(
                p.key_env.ends_with("_API_KEY") || p.key_env.ends_with("_KEY"),
                "{}: {}",
                p.id,
                p.key_env
            );
            assert!(
                p.key_env
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
                "{}",
                p.key_env
            );
            assert!(!p.key_env.starts_with("AWS_"), "{}", p.id);
        }
    }

    #[test]
    fn placeholder_rows_are_exactly_the_cloud_templates() {
        let templated: Vec<&str> = REGISTRY
            .iter()
            .filter(|p| p.base_url_has_placeholder())
            .map(|p| p.id)
            .collect();
        assert_eq!(templated, ["azure-openai", "bedrock"]);
    }

    #[test]
    fn verification_levels_are_stated_for_every_row() {
        let unverified: Vec<&str> = REGISTRY
            .iter()
            .filter(|p| p.verification == Verification::Unverified)
            .map(|p| p.id)
            .collect();
        // Only the free-form custom row has nothing to verify.
        assert_eq!(unverified, ["custom"]);
        for p in REGISTRY {
            if p.verification == Verification::Docs {
                assert!(
                    !p.docs_url.is_empty(),
                    "{}: verified from docs but no docs url",
                    p.id
                );
            }
        }
    }

    #[test]
    fn host_extraction_and_loopback_detection() {
        assert_eq!(
            url_host("https://API.OpenAI.com/v1").as_deref(),
            Some("api.openai.com")
        );
        assert_eq!(url_host("http://[::1]:8080/v1").as_deref(), Some("::1"));
        assert_eq!(
            url_host("http://127.0.0.1:11434/v1").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(url_host("ftp://x"), None);
        assert!(is_loopback_url("http://localhost:1234/v1"));
        assert!(is_loopback_url("http://127.0.0.5:1/v1"));
        assert!(is_loopback_url("http://[::1]:8080"));
        assert!(
            !is_loopback_url("http://192.168.1.5:11434/v1"),
            "a LAN host is not this machine"
        );
        assert!(!is_loopback_url("https://localhost.evil.test/v1"));
        assert!(!is_loopback_url("http://127.0.0.1.evil.test/v1"));
        // Four-label DNS names that merely start with 127. are not addresses.
        for evil in [
            "https://127.a.attacker.com/v1",
            "https://127.0.0.attacker/v1",
            "http://127.1.example.org:80",
            "http://127.0.0.256/v1",
            "http://127.0.0/v1",
            "http://localhost./v1",
            "http://foo.localhost/v1",
            "http://0.0.0.0:8080",
            "http://[::2]/v1",
            "http://[::]/v1",
            "http://2130706433/v1",
        ] {
            assert!(!is_loopback_url(evil), "{evil} is not this machine");
        }
        for good in [
            "http://127.255.255.254/v1",
            "http://[0:0:0:0:0:0:0:1]/v1",
            "http://[::ffff:127.0.0.1]:9/v1",
            "http://LOCALHOST:1/v1",
        ] {
            assert!(is_loopback_url(good), "{good} is this machine");
        }
        assert!(!key_destination_is_familiar(
            "OPENAI_API_KEY",
            "https://127.a.attacker.com/v1"
        ));
    }

    #[test]
    fn a_key_is_only_familiar_at_its_providers_own_host_or_this_machine() {
        assert!(key_destination_is_familiar(
            "OPENAI_API_KEY",
            "https://api.openai.com/v1"
        ));
        assert!(key_destination_is_familiar(
            "OPENAI_API_KEY",
            "http://127.0.0.1:9/v1"
        ));
        assert!(!key_destination_is_familiar(
            "OPENAI_API_KEY",
            "https://api.evil.test/v1"
        ));
        assert!(!key_destination_is_familiar(
            "ACME_KEY",
            "https://api.openai.com/v1"
        ));
        assert!(!key_destination_is_familiar(
            "OPENAI_API_KEY",
            "http://api.openai.com/v1"
        ));
        assert!(!key_destination_is_familiar(
            "OPENAI_API_KEY",
            "https://api.openai.com:8080/v1"
        ));
        assert!(!is_loopback_url("https://[::1]@remote.example/v1"));
        assert!(!is_loopback_url("https://remote.example\\@localhost/v1"));
        // OpenCode's model list lives off its chat base, on the same host.
        assert!(key_destination_is_familiar(
            "OPENCODE_API_KEY",
            "https://opencode.ai/inference/go/openai/v1"
        ));
    }
}
