//! Chat message and tool-calling wire types shared by every provider, plus the crate's HTTP
//! clients and the crate-owned Tokio runtime that drives them (see [`crate::client::ProviderClient`]
//! for the multi-provider chat client).

use std::future::Future;
use std::sync::OnceLock;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use tokio::runtime::{Handle, Runtime, RuntimeFlavor};

/// One chat message in the conversation. `content` is plain text; optional
/// `images` are base64 parts only sent when the client opts into them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageContent>,
    /// Present on `tool` role messages answering a previous tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Assistant messages may carry tool calls to be executed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            images: Vec::new(),
            tool_call_id: None,
            tool_calls: Vec::new(),
        }
    }
}

/// An in-message image, base64-encoded with its media type (e.g. `image/jpeg`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageContent {
    pub media_type: String,
    pub base64: String,
}

/// A tool the model may call, described to the endpoint as a function schema
/// per the OpenAI tool-calling wire format.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl Serialize for ToolDefinition {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            }
        })
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolDefinition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            function: Function,
        }
        #[derive(Deserialize)]
        struct Function {
            name: String,
            description: String,
            #[serde(default)]
            parameters: Value,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(ToolDefinition {
            name: wire.function.name,
            description: wire.function.description,
            parameters: wire.function.parameters,
        })
    }
}

/// A tool call emitted by the model. `arguments` is the parsed JSON object
/// produced from the wire format's JSON-encoded string.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

impl Serialize for ToolCall {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        json!({
            "id": self.id,
            "type": "function",
            "function": {
                "name": self.name,
                "arguments": self.arguments.to_string(),
            }
        })
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolCall {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            id: String,
            function: Function,
        }
        #[derive(Deserialize)]
        struct Function {
            name: String,
            #[serde(default)]
            arguments: String,
        }
        let wire = Wire::deserialize(deserializer)?;
        let arguments = match serde_json::from_str(&wire.function.arguments) {
            Ok(parsed) => parsed,
            Err(_) => Value::String(wire.function.arguments),
        };
        Ok(ToolCall {
            id: wire.id,
            name: wire.function.name,
            arguments,
        })
    }
}

/// The client for provider, server and health-check calls. It **never follows a redirect**:
/// reqwest only strips `Authorization` (not `x-api-key`, `api-key` or `x-goog-api-key`) when a
/// redirect leaves the host, and a 307/308 re-sends the whole body, so following one could hand a
/// key or an image the user confirmed for one host to another.
pub(crate) fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build the HTTP client")
    })
}

/// The client for downloading public files (Hugging Face and GitHub redirect to their CDNs). It
/// follows a few redirects, only to https, and is never used with a credential.
pub(crate) fn download_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 || attempt.url().scheme() != "https" {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .expect("failed to build the download client")
    })
}

/// Dedicated runtime owning every HTTP connection this crate opens. Its
/// workers run continuously (multi-threaded), so connection tasks parked in
/// the shared pool stay drivable from any thread or ambient runtime.
static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Runs a future to completion without panicking or blocking an ambient Tokio
/// runtime: inside a multi-thread runtime the current thread yields via
/// `block_in_place`; inside a current-thread runtime (or no runtime at all) the
/// future runs on the crate-owned runtime from a fresh thread.
pub(crate) fn block_on<F, T>(future: F) -> T
where
    F: Future<Output = T> + Send,
    T: Send,
{
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(future))
        }
        _ => std::thread::scope(|scope| {
            scope
                .spawn(|| RUNTIME.get_or_init(runtime).block_on(future))
                .join()
                .unwrap_or_else(|_| panic!("llm blocking task panicked"))
        }),
    }
}

/// The crate-owned runtime's handle, for tasks that outlive a single blocking call.
pub(crate) fn runtime_handle() -> Handle {
    RUNTIME.get_or_init(runtime).handle().clone()
}

fn runtime() -> Runtime {
    Runtime::new().expect("failed to build tokio runtime")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definition_and_call_wire_round_trip() {
        let tool = ToolDefinition {
            name: "find_similar".into(),
            description: "Find similar items.".into(),
            parameters: json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        };
        let wire = serde_json::to_value(&tool).unwrap();
        assert_eq!(wire["type"], "function");
        assert_eq!(wire["function"]["name"], "find_similar");
        let back: ToolDefinition = serde_json::from_value(wire).unwrap();
        assert_eq!(back, tool);

        let call = ToolCall {
            id: "call_9".into(),
            name: "find_similar".into(),
            arguments: json!({"id": "item-1"}),
        };
        let wire = serde_json::to_value(&call).unwrap();
        assert_eq!(wire["type"], "function");
        assert_eq!(wire["function"]["name"], "find_similar");
        assert_eq!(wire["function"]["arguments"], "{\"id\":\"item-1\"}");
        let back: ToolCall = serde_json::from_value(wire).unwrap();
        assert_eq!(back, call);
    }

    #[test]
    fn tool_call_keeps_unparseable_arguments_as_a_string() {
        let call: ToolCall = serde_json::from_value(json!({
            "id": "call_1",
            "type": "function",
            "function": {"name": "search_items", "arguments": "not json"}
        }))
        .unwrap();
        assert_eq!(call.arguments, Value::String("not json".into()));
    }

    #[test]
    fn block_on_without_a_runtime_uses_the_crate_runtime() {
        let crate_runtime = runtime_handle().id();
        let ran_on = block_on(async { Handle::current().id() });
        assert_eq!(ran_on, crate_runtime);
    }

    #[test]
    fn block_on_inside_current_thread_runtime_does_not_panic() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ambient = rt.handle().id();
        let ran_on = rt.block_on(async { block_on(async { Handle::current().id() }) });
        // A current-thread runtime cannot be blocked from inside itself, so the future
        // must run on the crate-owned runtime instead.
        assert_ne!(ran_on, ambient);
        assert_eq!(ran_on, runtime_handle().id());
    }

    #[test]
    fn block_on_inside_multi_thread_runtime_stays_on_the_ambient_runtime() {
        let rt = Runtime::new().unwrap();
        let ambient = rt.handle().id();
        let ran_on = rt.block_on(async {
            tokio::spawn(async { block_on(async { Handle::current().id() }) })
                .await
                .unwrap()
        });
        assert_eq!(ran_on, ambient);
    }

    #[test]
    fn block_on_drives_timers_and_returns_the_value() {
        let value = block_on(async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            42
        });
        assert_eq!(value, 42);
    }
}
