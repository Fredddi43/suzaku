//! `phoenixd` library target — exposes daemon state, HTTP router, local IPC, and MCP
//! handlers for the `phoenixd` binary and in-process integration tests (D7).

pub mod api;
pub mod assistant;
pub mod board_api;
pub mod comment_api;
pub mod folder_api;
mod funscript;
pub mod http;
mod image_copy;
pub mod ipc;
pub mod maintenance;
pub mod mcp;
mod mcp_library;
mod media_refresh;
pub mod original;
pub mod plugin_store_api;
pub(crate) mod render_cache;
pub mod rules_api;
pub mod server;
mod similar;
pub mod smart_folder_api;
pub mod state;
pub mod tag_api;
pub mod tag_manage_api;
pub mod trash_api;
pub mod tray;
mod video_frame;

#[cfg(test)]
mod api_tests;
