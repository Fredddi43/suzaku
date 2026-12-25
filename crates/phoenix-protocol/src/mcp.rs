use serde::{Deserialize, Serialize};
use serde_json::Value;

/// MCP tool call / result envelopes exposed by `phoenixd` (D7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolCall {
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolResult {
    pub ok: bool,
    pub payload: Value,
}
