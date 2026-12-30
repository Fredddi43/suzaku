//! Streaming chat replies: a server-sent-events parser and per-family accumulators that turn the
//! event stream into text deltas and, at the end, one [`ChatMessage`] (with its tool calls).
//!
//! Pure functions over bytes and JSON, so every family is tested against recorded streams with
//! no network. The client in [`crate::client`] feeds them as chunks arrive.

use std::collections::HashMap;

use phoenix_core::{PhoenixError, Result};
use serde_json::Value;

use crate::llm::{ChatMessage, ToolCall};
use crate::providers::ApiFamily;

/// One server-sent event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    /// The `event:` field, when the stream names its events (Anthropic does).
    pub event: Option<String>,
    /// The `data:` lines joined with `\n`.
    pub data: String,
}

/// Incremental SSE parser: push bytes as they arrive, get complete events back. Handles `\n\n`
/// and `\r\n\r\n` separators, multi-line data, comment lines and an event split across chunks.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
}

/// Most tool calls one reply may carry (a higher index is a broken or hostile stream).
pub const MAX_TOOL_CALLS: usize = 16;

/// A single event larger than this is a broken or hostile stream.
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() > MAX_EVENT_BYTES {
            return Err(PhoenixError::Protocol(
                "the reply stream sent an event that is far too large".into(),
            ));
        }
        let mut events = Vec::new();
        while let Some((end, sep)) = find_separator(&self.buffer) {
            let block: Vec<u8> = self.buffer.drain(..end + sep).take(end).collect();
            if let Some(event) = parse_block(&String::from_utf8_lossy(&block)) {
                events.push(event);
            }
        }
        Ok(events)
    }

    /// Whatever is left once the stream ends: a final event with no trailing blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        let rest = std::mem::take(&mut self.buffer);
        parse_block(&String::from_utf8_lossy(&rest))
    }
}

/// The index of the first blank-line separator and its length.
fn find_separator(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == b'\n' {
            if buf.get(i + 1) == Some(&b'\n') {
                return Some((i, 2));
            }
            if buf.get(i + 1) == Some(&b'\r') && buf.get(i + 2) == Some(&b'\n') {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

fn parse_block(block: &str) -> Option<SseEvent> {
    let mut event = SseEvent::default();
    let mut data: Vec<&str> = Vec::new();
    let mut any = false;
    for line in block.trim_end_matches('\r').lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => {
                event.event = Some(value.to_string());
                any = true;
            }
            "data" => {
                data.push(value);
                any = true;
            }
            _ => {}
        }
    }
    event.data = data.join("\n");
    any.then_some(event)
}

#[derive(Debug, Clone, Default)]
struct PartialTool {
    id: String,
    name: String,
    arguments: String,
}

/// Builds one assistant message from a family's event stream.
#[derive(Debug)]
pub struct StreamAccumulator {
    family: ApiFamily,
    text: String,
    tools: Vec<PartialTool>,
    /// Maps Anthropic's global `content_block` index (shared across thinking/text/tool_use
    /// blocks) to the dense tool slot inside `self.tools`.
    anthropic_tool_slots: HashMap<usize, usize>,
    done: bool,
}

impl StreamAccumulator {
    pub fn new(family: ApiFamily) -> Self {
        Self {
            family,
            text: String::new(),
            tools: Vec::new(),
            anthropic_tool_slots: HashMap::new(),
            done: false,
        }
    }

    /// Whether the stream said it is finished (`[DONE]`, `message_stop`).
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// The text received so far.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Applies one event; returns the new text it carried, if any. An error event from the
    /// provider is an `Err` carrying its message.
    pub fn feed(&mut self, event: &SseEvent) -> Result<Option<String>> {
        match self.family {
            ApiFamily::OpenAiCompat | ApiFamily::AzureOpenAi => self.feed_openai(event),
            ApiFamily::Anthropic => self.feed_anthropic(event),
        }
    }

    fn feed_openai(&mut self, event: &SseEvent) -> Result<Option<String>> {
        let data = event.data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(None);
        }
        if data.is_empty() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(data).map_err(|e| {
            PhoenixError::Protocol(format!("the reply stream sent invalid JSON: {e}"))
        })?;
        if value.get("error").is_some() {
            return Err(stream_error(&value));
        }
        let mut delta_text = None;
        for choice in value["choices"].as_array().map_or(&[][..], Vec::as_slice) {
            let delta = &choice["delta"];
            if let Some(piece) = delta["content"].as_str().filter(|s| !s.is_empty()) {
                self.text.push_str(piece);
                delta_text.get_or_insert_with(String::new).push_str(piece);
            }
            for call in delta["tool_calls"]
                .as_array()
                .map_or(&[][..], Vec::as_slice)
            {
                let index = call["index"].as_u64().unwrap_or(self.tools.len() as u64) as usize;
                if index >= MAX_TOOL_CALLS {
                    return Err(PhoenixError::Protocol(
                        "the reply stream sent too many tool calls".into(),
                    ));
                }
                if self.tools.len() <= index {
                    self.tools.resize(index + 1, PartialTool::default());
                }
                let tool = &mut self.tools[index];
                if let Some(id) = call["id"].as_str() {
                    tool.id = id.to_string();
                }
                if let Some(name) = call["function"]["name"].as_str() {
                    tool.name.push_str(name);
                }
                if let Some(args) = call["function"]["arguments"].as_str() {
                    tool.arguments.push_str(args);
                }
            }
            if choice["finish_reason"].as_str().is_some() {
                self.done = true;
            }
        }
        Ok(delta_text)
    }

    fn feed_anthropic(&mut self, event: &SseEvent) -> Result<Option<String>> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(data).map_err(|e| {
            PhoenixError::Protocol(format!("the reply stream sent invalid JSON: {e}"))
        })?;
        let kind = event
            .event
            .as_deref()
            .or_else(|| value["type"].as_str())
            .unwrap_or_default();
        match kind {
            "error" => Err(stream_error(&value)),
            "message_stop" => {
                self.done = true;
                Ok(None)
            }
            "content_block_start" => {
                let index = value["index"].as_u64().unwrap_or(0) as usize;
                let block = &value["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        let tool = PartialTool {
                            id: block["id"].as_str().unwrap_or_default().to_string(),
                            name: block["name"].as_str().unwrap_or_default().to_string(),
                            arguments: String::new(),
                        };
                        if let Some(&slot) = self.anthropic_tool_slots.get(&index) {
                            self.tools[slot] = tool;
                        } else {
                            if self.tools.len() >= MAX_TOOL_CALLS {
                                return Err(PhoenixError::Protocol(
                                    "the reply stream sent too many tool calls".into(),
                                ));
                            }
                            let slot = self.tools.len();
                            self.tools.push(tool);
                            self.anthropic_tool_slots.insert(index, slot);
                        }
                        Ok(None)
                    }
                    Some("text") => Ok(self.push_text(block["text"].as_str())),
                    _ => Ok(None),
                }
            }
            "content_block_delta" => {
                let index = value["index"].as_u64().unwrap_or(0) as usize;
                let delta = &value["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => Ok(self.push_text(delta["text"].as_str())),
                    Some("input_json_delta") => {
                        if let Some(&slot) = self.anthropic_tool_slots.get(&index)
                            && let Some(tool) = self.tools.get_mut(slot)
                        {
                            tool.arguments
                                .push_str(delta["partial_json"].as_str().unwrap_or_default());
                        }
                        Ok(None)
                    }
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    fn push_text(&mut self, piece: Option<&str>) -> Option<String> {
        let piece = piece.filter(|s| !s.is_empty())?;
        self.text.push_str(piece);
        Some(piece.to_string())
    }

    /// The finished assistant message. Tool-call arguments that never became valid JSON are kept
    /// as the raw string, like the non-streaming parser does.
    pub fn finish(self) -> ChatMessage {
        let tool_calls = self
            .tools
            .into_iter()
            .filter(|t| !t.name.is_empty())
            .map(|t| ToolCall {
                id: t.id,
                name: t.name,
                arguments: if t.arguments.trim().is_empty() {
                    Value::Object(Default::default())
                } else {
                    serde_json::from_str(&t.arguments).unwrap_or(Value::String(t.arguments))
                },
            })
            .collect();
        ChatMessage {
            role: "assistant".into(),
            content: self.text,
            images: Vec::new(),
            tool_call_id: None,
            tool_calls,
        }
    }
}

fn stream_error(value: &Value) -> PhoenixError {
    let message = value["error"]["message"]
        .as_str()
        .or_else(|| value["error"].as_str())
        .unwrap_or("the provider reported an error in the reply stream");
    PhoenixError::Protocol(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OPENAI_TEXT: &str = include_str!("../fixtures/stream_openai_text.sse");
    const OPENAI_TOOLS: &str = include_str!("../fixtures/stream_openai_tools.sse");
    const ANTHROPIC_TOOL: &str = include_str!("../fixtures/stream_anthropic_tool.sse");

    fn run(family: ApiFamily, stream: &str, chunk: usize) -> (String, ChatMessage) {
        let mut parser = SseParser::new();
        let mut acc = StreamAccumulator::new(family);
        let mut streamed = String::new();
        let bytes = stream.as_bytes();
        for part in bytes.chunks(chunk) {
            for ev in parser.push(part).unwrap() {
                if let Some(d) = acc.feed(&ev).unwrap() {
                    streamed.push_str(&d);
                }
            }
        }
        if let Some(ev) = parser.finish()
            && let Some(d) = acc.feed(&ev).unwrap()
        {
            streamed.push_str(&d);
        }
        assert!(acc.is_done(), "the stream ended without its terminator");
        (streamed, acc.finish())
    }

    #[test]
    fn events_split_across_chunks_parse_the_same_as_whole() {
        for chunk in [1, 3, 7, 64, 100_000] {
            let (streamed, msg) = run(ApiFamily::OpenAiCompat, OPENAI_TEXT, chunk);
            assert_eq!(streamed, "Found 12 untagged items.", "chunk size {chunk}");
            assert_eq!(msg.content, streamed);
            assert!(msg.tool_calls.is_empty());
        }
    }

    #[test]
    fn crlf_comments_and_multiline_data_are_handled() {
        let mut p = SseParser::new();
        let events = p
            .push(b": keep-alive\r\n\r\nevent: ping\r\ndata: a\r\ndata: b\r\n\r\ndata: tail")
            .unwrap();
        assert_eq!(
            events,
            vec![SseEvent {
                event: Some("ping".into()),
                data: "a\nb".into()
            }]
        );
        assert_eq!(p.finish().unwrap().data, "tail");
        assert!(p.finish().is_none());
    }

    #[test]
    fn a_runaway_tool_call_index_is_refused() {
        let mut acc = StreamAccumulator::new(ApiFamily::OpenAiCompat);
        let data = format!(
            r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":{MAX_TOOL_CALLS},"id":"c","function":{{"name":"f"}}}}]}}}}]}}"#
        );
        assert!(
            acc.feed(&SseEvent { event: None, data })
                .unwrap_err()
                .to_string()
                .contains("too many tool calls")
        );
        let mut acc = StreamAccumulator::new(ApiFamily::Anthropic);
        for i in 0..MAX_TOOL_CALLS {
            let data = format!(
                r#"{{"type":"content_block_start","index":{i},"content_block":{{"type":"tool_use","id":"c{i}","name":"f{i}"}}}}"#
            );
            acc.feed(&SseEvent {
                event: Some("content_block_start".into()),
                data,
            })
            .unwrap();
        }
        let data = format!(
            r#"{{"type":"content_block_start","index":{MAX_TOOL_CALLS},"content_block":{{"type":"tool_use","id":"overflow","name":"f"}}}}"#
        );
        assert!(
            acc.feed(&SseEvent {
                event: Some("content_block_start".into()),
                data
            })
            .unwrap_err()
            .to_string()
            .contains("too many tool calls")
        );
    }

    #[test]
    fn anthropic_allows_tool_call_after_many_thinking_and_text_blocks() {
        let mut acc = StreamAccumulator::new(ApiFamily::Anthropic);
        // Emit 20 alternating thinking and text blocks (indices 0..20) before a tool_use block.
        for i in 0..20 {
            if i % 2 == 0 {
                acc.feed(&SseEvent {
                    event: Some("content_block_start".into()),
                    data: format!(
                        r#"{{"type":"content_block_start","index":{i},"content_block":{{"type":"thinking","thinking":""}}}}"#
                    ),
                })
                .unwrap();
            } else {
                acc.feed(&SseEvent {
                    event: Some("content_block_start".into()),
                    data: format!(
                        r#"{{"type":"content_block_start","index":{i},"content_block":{{"type":"text","text":"step "}}}}"#
                    ),
                })
                .unwrap();
            }
        }
        acc.feed(&SseEvent {
            event: Some("content_block_start".into()),
            data: r#"{"type":"content_block_start","index":20,"content_block":{"type":"tool_use","id":"toolu_20","name":"find_similar"}}"#.into(),
        })
        .unwrap();
        acc.feed(&SseEvent {
            event: Some("content_block_delta".into()),
            data: r#"{"type":"content_block_delta","index":20,"delta":{"type":"input_json_delta","partial_json":"{\"id\":42}"}}"#.into(),
        })
        .unwrap();
        acc.feed(&SseEvent {
            event: Some("message_stop".into()),
            data: r#"{"type":"message_stop"}"#.into(),
        })
        .unwrap();

        assert!(acc.is_done());
        let msg = acc.finish();
        assert_eq!(msg.content, "step ".repeat(10));
        assert_eq!(msg.tool_calls.len(), 1);
        assert_eq!(msg.tool_calls[0].id, "toolu_20");
        assert_eq!(msg.tool_calls[0].name, "find_similar");
        assert_eq!(msg.tool_calls[0].arguments, json!({"id": 42}));
    }

    #[test]
    fn an_oversized_event_is_refused() {
        let mut p = SseParser::new();
        assert!(p.push(&vec![b'x'; MAX_EVENT_BYTES + 1]).is_err());
    }

    #[test]
    fn openai_tool_call_fragments_are_joined_by_index() {
        let (streamed, msg) = run(ApiFamily::OpenAiCompat, OPENAI_TOOLS, 11);
        assert_eq!(streamed, "Let me look.");
        assert_eq!(msg.tool_calls.len(), 2);
        assert_eq!(msg.tool_calls[0].id, "call_a");
        assert_eq!(msg.tool_calls[0].name, "find_untagged_items");
        assert_eq!(
            msg.tool_calls[0].arguments,
            json!({}),
            "no arguments is an empty object"
        );
        assert_eq!(msg.tool_calls[1].name, "propose_rating");
        assert_eq!(msg.tool_calls[1].arguments, json!({"rating": 4}));
    }

    #[test]
    fn anthropic_text_and_tool_use_blocks_are_assembled() {
        let (streamed, msg) = run(ApiFamily::Anthropic, ANTHROPIC_TOOL, 13);
        assert_eq!(streamed, "I'll rate them.");
        assert_eq!(msg.tool_calls.len(), 1);
        assert_eq!(msg.tool_calls[0].id, "toolu_01");
        assert_eq!(msg.tool_calls[0].arguments, json!({"rating": 5}));
    }

    #[test]
    fn an_error_event_surfaces_the_providers_message() {
        let mut acc = StreamAccumulator::new(ApiFamily::OpenAiCompat);
        let err = acc
            .feed(&SseEvent {
                event: None,
                data: r#"{"error":{"message":"The server is overloaded"}}"#.into(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("overloaded"));
        let mut acc = StreamAccumulator::new(ApiFamily::Anthropic);
        let err = acc
            .feed(&SseEvent {
                event: Some("error".into()),
                data:
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
                        .into(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("Overloaded"));
    }

    #[test]
    fn malformed_json_in_an_event_is_an_error_not_a_panic() {
        let mut acc = StreamAccumulator::new(ApiFamily::OpenAiCompat);
        assert!(
            acc.feed(&SseEvent {
                event: None,
                data: "{not json".into()
            })
            .is_err()
        );
    }

    #[test]
    fn unparseable_tool_arguments_are_kept_as_text() {
        let mut acc = StreamAccumulator::new(ApiFamily::OpenAiCompat);
        acc.feed(&SseEvent {
            event: None,
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"f","arguments":"{\"a\":"}}]}}]}"#.into(),
        })
        .unwrap();
        let msg = acc.finish();
        assert_eq!(msg.tool_calls[0].arguments, Value::String("{\"a\":".into()));
    }
}
