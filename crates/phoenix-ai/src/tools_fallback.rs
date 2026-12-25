//! Tool use for models that have no native function calling: the tools are described in the
//! system prompt and the model answers with one small JSON object, which is parsed back into the
//! same [`ToolCall`] the native path produces. Tolerant by design: code fences, prose around the
//! JSON and a plain-text answer all degrade to "just a reply" instead of failing.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::llm::{ToolCall, ToolDefinition};
use crate::providers::ProviderSpec;
use crate::wire::ModelInfo;

/// Whether to send tools natively: the provider's API supports them and the model's list entry
/// does not say otherwise. (A model that answers "tools unsupported" anyway is retried with the
/// fallback by the caller.)
pub fn supports_native_tools(spec: &ProviderSpec, model: Option<&ModelInfo>) -> bool {
    spec.caps.tools && model.is_none_or(|m| m.tools != Some(false))
}

/// The system-prompt addendum that teaches a model the JSON protocol.
pub fn fallback_instructions(tools: &[ToolDefinition]) -> String {
    let mut out = String::from(
        "You can call tools. Reply with ONE JSON object and nothing else, in this shape:\n\
         {\"reply\": \"<what to tell the user>\", \"call\": null}\n\
         or, to use a tool:\n\
         {\"reply\": \"<short note>\", \"call\": {\"name\": \"<tool name>\", \"arguments\": {<arguments>}}}\n\
         Call at most one tool per reply. Tools:\n",
    );
    for t in tools {
        out.push_str(&format!(
            "- {}: {} Arguments schema: {}\n",
            t.name, t.description, t.parameters
        ));
    }
    out
}

/// A parsed fallback reply.
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackReply {
    pub reply: String,
    pub call: Option<ToolCall>,
}

/// Parses a model's answer to the JSON protocol. Never fails: text that is not the protocol is
/// returned whole as the reply.
pub fn parse_fallback_reply(text: &str) -> FallbackReply {
    let plain = || FallbackReply {
        reply: text.trim().to_string(),
        call: None,
    };
    let Some(object) = extract_json_object(text) else {
        return plain();
    };
    let call_value = ["call", "tool_call", "tool"]
        .iter()
        .map(|k| &object[*k])
        .find(|v| !v.is_null());
    let reply = object["reply"]
        .as_str()
        .or_else(|| object["message"].as_str());
    if reply.is_none() && call_value.is_none() {
        return plain();
    }
    let call = call_value.and_then(|c| {
        // `"call": "name"` with sibling `arguments`, or `"call": {"name", "arguments"}`.
        let (name, args) = match c {
            Value::String(name) => (name.clone(), object["arguments"].clone()),
            Value::Object(_) => (
                c["name"]
                    .as_str()
                    .or_else(|| c["tool"].as_str())?
                    .to_string(),
                if c["arguments"].is_null() {
                    c["parameters"].clone()
                } else {
                    c["arguments"].clone()
                },
            ),
            _ => return None,
        };
        let arguments = match args {
            Value::Null => json!({}),
            Value::String(raw) => serde_json::from_str(&raw).unwrap_or(Value::String(raw)),
            other => other,
        };
        // Unique per call: a conversation maps each tool result back to its call by id.
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Some(ToolCall {
            id: format!("fallback-call-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            name,
            arguments,
        })
    });
    FallbackReply {
        reply: reply.unwrap_or_default().trim().to_string(),
        call,
    }
}

/// The first JSON object in `text`, ignoring a markdown fence or prose around it.
pub fn extract_json_object(text: &str) -> Option<Value> {
    let mut from = 0;
    while let Some(offset) = text[from..].find('{') {
        let start = from + offset;
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        if let Some(Ok(v)) = stream.next()
            && v.is_object()
        {
            return Some(v);
        }
        from = start + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers;

    fn tool() -> ToolDefinition {
        ToolDefinition {
            name: "propose_rating".into(),
            description: "Rate the selected items.".into(),
            parameters: json!({"type":"object","properties":{"rating":{"type":"integer"}}}),
        }
    }

    #[test]
    fn instructions_name_every_tool_and_the_json_shape() {
        let text = fallback_instructions(&[tool()]);
        assert!(
            text.contains("propose_rating")
                && text.contains("\"call\"")
                && text.contains("ONE JSON object"),
            "{text}"
        );
    }

    #[test]
    fn a_clean_object_with_a_call_becomes_a_tool_call() {
        let r = parse_fallback_reply(
            r#"{"reply":"Rating them.","call":{"name":"propose_rating","arguments":{"rating":4}}}"#,
        );
        assert_eq!(r.reply, "Rating them.");
        let call = r.call.unwrap();
        assert_eq!(
            (call.name.as_str(), call.arguments),
            ("propose_rating", json!({"rating":4}))
        );
    }

    #[test]
    fn fences_prose_and_a_null_call_are_tolerated() {
        let fenced = "Sure!\n```json\n{\"reply\": \"Done.\", \"call\": null}\n```\nAnything else?";
        assert_eq!(
            parse_fallback_reply(fenced),
            FallbackReply {
                reply: "Done.".into(),
                call: None
            }
        );
        let loose =
            parse_fallback_reply("I think {\"call\":{\"name\":\"find_untagged_items\"}} is right");
        assert_eq!(
            loose.call.unwrap().arguments,
            json!({}),
            "missing arguments are an empty object"
        );
    }

    #[test]
    fn every_parsed_call_gets_its_own_id() {
        let a = parse_fallback_reply(r#"{"reply":"","call":{"name":"search","arguments":{}}}"#)
            .call
            .unwrap();
        let b = parse_fallback_reply(r#"{"reply":"","call":{"name":"navigate","arguments":{}}}"#)
            .call
            .unwrap();
        assert_ne!(a.id, b.id, "reusing one id mislabels later tool results");
        assert!(a.id.starts_with("fallback-call-"));
    }

    #[test]
    fn alternative_spellings_are_accepted() {
        let r = parse_fallback_reply(
            r#"{"reply":"x","tool":"propose_rating","arguments":"{\"rating\":2}"}"#,
        );
        assert_eq!(r.call.unwrap().arguments, json!({"rating":2}));
        let r = parse_fallback_reply(r#"{"tool_call":{"tool":"a","parameters":{"k":1}}}"#);
        assert_eq!(r.call.as_ref().unwrap().name, "a");
        assert_eq!(r.reply, "");
    }

    #[test]
    fn text_that_is_not_the_protocol_is_just_a_reply() {
        assert_eq!(
            parse_fallback_reply("  Hello there.  "),
            FallbackReply {
                reply: "Hello there.".into(),
                call: None
            }
        );
        // JSON that is not ours is shown as text, not swallowed.
        let other = r#"{"unrelated": true}"#;
        assert_eq!(parse_fallback_reply(other).reply, other);
        // Broken JSON too.
        assert_eq!(parse_fallback_reply("{\"reply\": \"cut off").call, None);
    }

    #[test]
    fn native_tools_follow_the_provider_and_the_model() {
        let openai = providers::find("openai").unwrap();
        let perplexity = providers::find("perplexity").unwrap();
        assert!(supports_native_tools(openai, None));
        assert!(!supports_native_tools(perplexity, None));
        let m = |tools| ModelInfo {
            id: "m".into(),
            name: None,
            kind: crate::wire::ModelKind::Chat,
            vision: None,
            tools,
            context: None,
        };
        assert!(supports_native_tools(openai, Some(&m(Some(true)))));
        assert!(supports_native_tools(openai, Some(&m(None))));
        assert!(!supports_native_tools(openai, Some(&m(Some(false)))));
    }
}
