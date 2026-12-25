//! Wire-level IPC, RPC, thumbnail frame, watch event, remote pairing, and MCP protocol types
//! shared between `phoenixd`, `phoenix-desktop`, `phoenix-cli`, and the mobile app (D7).

pub mod loopback;
pub mod mcp;
pub mod remote;
pub mod rpc;
pub mod thumb;
pub mod watch;

pub use mcp::{McpToolCall, McpToolResult};
pub use remote::{DeviceInfo, PairingTicket};
pub use rpc::{
    ItemSummary, LibraryStats, QueryHandle, RpcEnvelope, RpcRequest, RpcResponse, ServerEvent,
    WindowRequest, WindowResponse,
};
pub use thumb::{ThumbBatchFrame, ThumbFrameEntry, ThumbRequest, ThumbTier};
pub use watch::WatchEvent;
